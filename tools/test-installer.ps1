<#
.SYNOPSIS
  Installs, checks and uninstalls a Nova Player Setup in a temporary directory.

.DESCRIPTION
  Runs a per-user silent install with only the bundledtools task selected by
  default. Checks the payload, tool files, pinned rqbit hash, PE subsystem and
  settings preservation. Temporary files are removed on success and failure.
  Existing Nova Player installs or a running Nova Player process
  stop the test before it changes anything.

  Nova Player has no --help mode. The app is not launched unless -Launch is
  passed. That optional check uses DISPLAY2 and isolated APPDATA/LOCALAPPDATA
  directories, then closes only the process it started. -Associate opts in to
  real HKCU association writes and requires that Nova's association keys are not
  already registered. -Startup opts in to the per-user Run value and requires
  that no NovaPlayer Run value already exists.

.PARAMETER Setup
  Path to NovaPlayer-Setup-<version>.exe.

.PARAMETER ExpectedVersion
  Optional numeric installer version, such as 0.2.0 or 0.2.0.1.

.EXAMPLE
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools\test-installer.ps1 -Setup .\dist\NovaPlayer-Setup-0.2.0.exe -ExpectedVersion 0.2.0

.EXAMPLE
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools\test-installer.ps1 -Setup .\dist\NovaPlayer-Setup-0.2.0.exe -Associate -Launch
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true, Position = 0)]
    [string]$Setup,

    [Parameter(Position = 1)]
    [string]$ExpectedVersion,

    [switch]$Associate,
    [switch]$Startup,
    [switch]$Launch
)

$ErrorActionPreference = 'Stop'
$script:PinnedRqbitSha256 = '9FB0C0DBE63EA7CA04611039E0244E570D115E79D3A0D4AC2BBA22B9D80F3CBC'
$script:InstallTimeoutSeconds = 600
$script:UninstallTimeoutSeconds = 300
$script:LaunchTimeoutSeconds = 30
$script:AudioExtensions = @(
    '.aac', '.aif', '.aiff', '.amr', '.ape', '.au', '.ac3', '.dts', '.flac', '.m4a',
    '.mka', '.mp3', '.oga', '.ogg', '.opus', '.tta', '.wav', '.wma', '.wv'
)
$script:AssociationExtensions = @(
    '.3gp', '.asf', '.avi', '.divx', '.f4v', '.flv', '.gif', '.mkv', '.m2ts', '.m4v',
    '.mov', '.mp4', '.mpeg', '.mpg', '.mts', '.mxf', '.nut', '.ogv', '.rm', '.rmvb',
    '.ts', '.vob', '.webm', '.wmv', '.m3u', '.m3u8'
) + $script:AudioExtensions
$script:PlaylistExtensions = @('.m3u', '.m3u8')
$script:RunPath = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'

function Write-Step {
    param([string]$Message)
    Write-Host "==> $Message"
}

function Assert-True {
    param([bool]$Condition, [string]$Message)
    if (-not $Condition) { throw $Message }
}

function ConvertTo-WindowsArgument {
    param([AllowEmptyString()][string]$Value)
    if ($Value.Length -eq 0) { return '""' }
    if ($Value -notmatch '[\s"]') { return $Value }

    $builder = New-Object System.Text.StringBuilder
    [void]$builder.Append('"')
    $slashes = 0
    foreach ($character in $Value.ToCharArray()) {
        if ($character -eq '\') {
            $slashes++
            continue
        }
        if ($character -eq '"') {
            [void]$builder.Append('\', ($slashes * 2 + 1))
            [void]$builder.Append('"')
            $slashes = 0
            continue
        }
        if ($slashes -gt 0) { [void]$builder.Append('\', $slashes) }
        [void]$builder.Append($character)
        $slashes = 0
    }
    if ($slashes -gt 0) { [void]$builder.Append('\', ($slashes * 2)) }
    return $builder.ToString()
}

function Invoke-SilentProcess {
    param(
        [string]$FilePath,
        [string[]]$Arguments,
        [int]$TimeoutSeconds
    )

    $startInfo = New-Object System.Diagnostics.ProcessStartInfo
    $startInfo.FileName = $FilePath
    $startInfo.Arguments = (($Arguments | ForEach-Object { ConvertTo-WindowsArgument $_ }) -join ' ')
    $startInfo.WorkingDirectory = Split-Path -Parent $FilePath
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true

    $process = New-Object System.Diagnostics.Process
    $process.StartInfo = $startInfo
    $process.Start() | Out-Null
    $stdoutTask = $process.StandardOutput.ReadToEndAsync()
    $stderrTask = $process.StandardError.ReadToEndAsync()
    $timedOut = -not $process.WaitForExit($TimeoutSeconds * 1000)
    if ($timedOut) {
        try {
            if (-not $process.HasExited) { $process.Kill() }
        }
        catch [InvalidOperationException] { }
        $process.WaitForExit() | Out-Null
    }
    $stdoutTask.Wait()
    $stderrTask.Wait()
    $output = (($stdoutTask.Result + "`n" + $stderrTask.Result).Trim())
    if ($timedOut) { throw "$FilePath timed out after $TimeoutSeconds seconds. $output" }
    if ($process.ExitCode -ne 0) {
        throw "$FilePath failed with exit code $($process.ExitCode). $output"
    }
    Write-Host "  Exit code: 0"
    if ($output) { Write-Host $output }
}

function Wait-PathRemoval {
    param([string]$Path, [int]$TimeoutSeconds = 30)
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    while ((Test-Path -LiteralPath $Path) -and (Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 250
    }
    return -not (Test-Path -LiteralPath $Path)
}

function Test-VersionMatch {
    param([string]$Actual, [string]$Expected)
    if ([string]::IsNullOrWhiteSpace($Actual)) { return $false }
    $actualParts = $Actual.Trim().Split('.')
    $expectedParts = $Expected.Trim().Split('.')
    if ($actualParts.Count -lt $expectedParts.Count) { return $false }
    for ($index = 0; $index -lt $expectedParts.Count; $index++) {
        if ($actualParts[$index].Trim() -cne $expectedParts[$index].Trim()) { return $false }
    }
    return $true
}

function Assert-Version {
    param([string]$Path, [string]$Label, [switch]$Required)
    $info = [Diagnostics.FileVersionInfo]::GetVersionInfo($Path)
    $version = [string]$info.FileVersion
    if ([string]::IsNullOrWhiteSpace($version)) { $version = [string]$info.ProductVersion }
    $version = $version.Trim()
    if ([string]::IsNullOrWhiteSpace($version)) {
        Assert-True (-not $Required) "$Label does not contain version metadata."
        Write-Host "  $Label version: <not embedded>"
        return
    }
    Write-Host "  $Label version: $version"
    if ($ExpectedVersion) {
        Assert-True (Test-VersionMatch -Actual $version -Expected $ExpectedVersion) `
            "$Label version '$version' does not match expected '$ExpectedVersion'."
    }
}

function Get-PeSubsystem {
    param([string]$Path)
    $bytes = [IO.File]::ReadAllBytes($Path)
    Assert-True ($bytes.Length -ge 64) "Not a PE file: $Path"
    Assert-True ([BitConverter]::ToUInt16($bytes, 0) -eq 0x5A4D) "Missing MZ header: $Path"

    $peOffset = [BitConverter]::ToInt32($bytes, 0x3C)
    Assert-True ($peOffset -ge 0 -and $peOffset + 24 -le $bytes.Length) "Invalid PE header offset: $Path"
    Assert-True ([BitConverter]::ToUInt32($bytes, $peOffset) -eq 0x00004550) "Missing PE signature: $Path"

    $machine = [BitConverter]::ToUInt16($bytes, $peOffset + 4)
    $optionalSize = [BitConverter]::ToUInt16($bytes, $peOffset + 20)
    $optionalOffset = $peOffset + 24
    Assert-True ($optionalOffset + $optionalSize -le $bytes.Length) "Truncated PE optional header: $Path"
    Assert-True ($optionalSize -ge 70) "PE optional header is too short: $Path"

    $magic = [BitConverter]::ToUInt16($bytes, $optionalOffset)
    Assert-True ($magic -in @(0x10B, 0x20B)) "Unsupported PE optional header magic 0x$($magic.ToString('X4')): $Path"
    $subsystem = [BitConverter]::ToUInt16($bytes, $optionalOffset + 68)
    return [pscustomobject]@{
        Machine = '0x{0:X4}' -f $machine
        Subsystem = $subsystem
    }
}

function Get-RegistryValue {
    param([string]$Path, [string]$Name)
    if (-not (Test-Path -LiteralPath $Path)) { return $null }
    $item = Get-Item -LiteralPath $Path
    if (-not $item.GetValueNames().Contains($Name)) { return $null }
    return $item.GetValue($Name, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
}

function Get-NovaProgId {
    param([string]$Extension)
    if ($Extension -in $script:PlaylistExtensions) { return 'NovaPlayer.Playlist' }
    if ($Extension -in $script:AudioExtensions) { return 'NovaPlayer.Audio' }
    return 'NovaPlayer.Video'
}

function Get-AssociationSnapshot {
    $values = [ordered]@{}
    foreach ($extension in $script:PlaylistExtensions) {
        $values["OpenWithProgids/$extension"] = Get-RegistryValue -Path "HKCU:\Software\Classes\$extension\OpenWithProgids" -Name 'NovaPlayer.Playlist'
        $values["LegacyVideo/$extension"] = Get-RegistryValue -Path "HKCU:\Software\Classes\$extension\OpenWithProgids" -Name 'NovaPlayer.Video'
        $values["Capabilities/$extension"] = Get-RegistryValue -Path 'HKCU:\Software\NovaPlayer\Capabilities\FileAssociations' -Name $extension
    }
    $values['PlaylistCommand'] = Get-RegistryValue -Path 'HKCU:\Software\Classes\NovaPlayer.Playlist\shell\open\command' -Name ''
    $values['ProtocolCommand'] = Get-RegistryValue -Path 'HKCU:\Software\Classes\nova\shell\open\command' -Name ''
    $values['ProtocolFlag'] = Get-RegistryValue -Path 'HKCU:\Software\Classes\nova' -Name 'URL Protocol'
    return [pscustomobject]$values
}

function Get-StartupSnapshot {
    return [pscustomobject]@{
        Run = Get-RegistryValue -Path $script:RunPath -Name 'NovaPlayer'
    }
}

function Test-SameSnapshot {
    param($Expected, $Actual, [string]$Label)
    $expectedJson = ConvertTo-Json -InputObject $Expected -Compress
    $actualJson = ConvertTo-Json -InputObject $Actual -Compress
    Assert-True ($expectedJson -ceq $actualJson) "$Label changed. Before=$expectedJson After=$actualJson"
}

function Get-DirectoryFingerprint {
    param([string]$Path)
    if (-not (Test-Path -LiteralPath $Path -PathType Container)) { return '<absent>' }

    $sha = [Security.Cryptography.SHA256]::Create()
    try {
        $entries = @(Get-ChildItem -LiteralPath $Path -Recurse -Force | Sort-Object FullName)
        foreach ($entry in $entries) {
            $relative = $entry.FullName.Substring($Path.Length).TrimStart([char[]]@('\', '/'))
            $kind = if ($entry.PSIsContainer) { 'D/' } else { 'F/' }
            $nameBytes = [Text.Encoding]::UTF8.GetBytes($kind + $relative)
            $sha.TransformBlock($nameBytes, 0, $nameBytes.Length, $null, 0) | Out-Null
            if (-not $entry.PSIsContainer) {
                $content = [IO.File]::ReadAllBytes($entry.FullName)
                $sha.TransformBlock($content, 0, $content.Length, $null, 0) | Out-Null
            }
        }
        $sha.TransformFinalBlock(@(), 0, 0) | Out-Null
        return ([BitConverter]::ToString($sha.Hash) -replace '-', '')
    }
    finally { $sha.Dispose() }
}

function Restore-Settings {
    param([string]$Path, [string]$Backup, [bool]$Existed)
    if (Test-Path -LiteralPath $Path) { Remove-Item -LiteralPath $Path -Recurse -Force }
    if ($Existed -and (Test-Path -LiteralPath $Backup)) {
        Copy-Item -LiteralPath $Backup -Destination $Path -Recurse -Force
    }
}

function Get-NovaUninstallEntries {
    $root = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall'
    if (-not (Test-Path -LiteralPath $root)) { return @() }
    $entries = New-Object 'Collections.Generic.List[object]'
    foreach ($key in @(Get-ChildItem -LiteralPath $root -ErrorAction SilentlyContinue)) {
        $properties = Get-ItemProperty -LiteralPath $key.PSPath -ErrorAction SilentlyContinue
        if ($null -ne $properties -and [string]$properties.DisplayName -like 'Nova Player*') {
            $entries.Add([pscustomobject]@{
                Path = $key.PSPath
                DisplayName = $properties.DisplayName
                DisplayVersion = $properties.DisplayVersion
                InstallLocation = $properties.InstallLocation
            })
        }
    }
    return $entries.ToArray()
}

function Test-NoNovaAssociationRegistration {
    $paths = @(
        'HKCU:\Software\Classes\NovaPlayer.Video',
        'HKCU:\Software\Classes\NovaPlayer.Audio',
        'HKCU:\Software\Classes\NovaPlayer.Playlist',
        'HKCU:\Software\Classes\nova',
        'HKCU:\Software\NovaPlayer'
    )
    foreach ($path in $paths) {
        Assert-True (-not (Test-Path -LiteralPath $path)) "-Associate requires an unregistered Nova Player. Existing key: $path"
    }
    Assert-True ($null -eq (Get-RegistryValue -Path 'HKCU:\Software\RegisteredApplications' -Name 'NovaPlayer')) `
        '-Associate requires an unregistered Nova Player. HKCU RegisteredApplications already contains NovaPlayer.'
    foreach ($extension in $script:AssociationExtensions) {
        $progId = Get-NovaProgId -Extension $extension
        $value = Get-RegistryValue -Path "HKCU:\Software\Classes\$extension\OpenWithProgids" -Name $progId
        Assert-True ($null -eq $value) "-Associate requires an unregistered Nova Player. Existing OpenWithProgids entry: $extension\$progId"
    }
}

function Remove-NovaAssociationRegistration {
    foreach ($extension in $script:AssociationExtensions) {
        $progId = Get-NovaProgId -Extension $extension
        $path = "HKCU:\Software\Classes\$extension\OpenWithProgids"
        if (Test-Path -LiteralPath $path) {
            $item = Get-Item -LiteralPath $path
            if ($item.GetValueNames().Contains($progId)) {
                Remove-ItemProperty -LiteralPath $path -Name $progId -ErrorAction SilentlyContinue
            }
            $item = Get-Item -LiteralPath $path -ErrorAction SilentlyContinue
            if ($null -ne $item -and $item.ValueCount -eq 0 -and $item.SubKeyCount -eq 0) {
                Remove-Item -LiteralPath $path -ErrorAction SilentlyContinue
            }
        }
    }
    foreach ($path in @(
        'HKCU:\Software\Classes\NovaPlayer.Video',
        'HKCU:\Software\Classes\NovaPlayer.Audio',
        'HKCU:\Software\Classes\NovaPlayer.Playlist',
        'HKCU:\Software\Classes\nova',
        'HKCU:\Software\NovaPlayer'
    )) {
        if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path -Recurse -Force -ErrorAction SilentlyContinue }
    }
    $registered = 'HKCU:\Software\RegisteredApplications'
    if (Test-Path -LiteralPath $registered) {
        $item = Get-Item -LiteralPath $registered
        if ($item.GetValueNames().Contains('NovaPlayer')) {
            Remove-ItemProperty -LiteralPath $registered -Name 'NovaPlayer' -ErrorAction SilentlyContinue
        }
    }
}

function Assert-Associations {
    param([bool]$Expected, $Before)
    $after = Get-AssociationSnapshot
    if (-not $Expected) {
        Test-SameSnapshot -Expected $Before -Actual $after -Label 'M3U/M3U8, playlist and protocol registrations'
        Write-Host '  M3U/M3U8, playlist and protocol registrations unchanged.'
        return
    }

    foreach ($extension in $script:PlaylistExtensions) {
        $openWith = Get-RegistryValue -Path "HKCU:\Software\Classes\$extension\OpenWithProgids" -Name 'NovaPlayer.Playlist'
        Assert-True ($null -ne $openWith) "Missing $extension OpenWithProgids value NovaPlayer.Playlist."
        $legacy = Get-RegistryValue -Path "HKCU:\Software\Classes\$extension\OpenWithProgids" -Name 'NovaPlayer.Video'
        Assert-True ($null -eq $legacy) "$extension must not use NovaPlayer.Video for playlists."
        $capability = Get-RegistryValue -Path 'HKCU:\Software\NovaPlayer\Capabilities\FileAssociations' -Name $extension
        Assert-True ($capability -ceq 'NovaPlayer.Playlist') "Missing $extension playlist capability mapping."
    }
    $playlistCommand = Get-RegistryValue -Path 'HKCU:\Software\Classes\NovaPlayer.Playlist\shell\open\command' -Name ''
    Assert-True (($null -ne $playlistCommand) -and $playlistCommand.EndsWith('" "%1"')) `
        'Missing quoted NovaPlayer.Playlist open command.'
    $protocolCommand = Get-RegistryValue -Path 'HKCU:\Software\Classes\nova\shell\open\command' -Name ''
    Assert-True (($null -ne $protocolCommand) -and $protocolCommand.EndsWith('" "%1"')) `
        'Missing quoted nova:// open command.'
    Assert-True ($null -ne (Get-RegistryValue -Path 'HKCU:\Software\Classes\nova' -Name 'URL Protocol')) `
        'Missing nova:// URL Protocol value.'
    Assert-True ((Get-RegistryValue -Path 'HKCU:\Software\RegisteredApplications' -Name 'NovaPlayer') -ceq 'Software\NovaPlayer\Capabilities') `
        'NovaPlayer is missing from RegisteredApplications.'
    Write-Host '  M3U/M3U8, playlist ProgID and nova:// protocol registered.'
}

function Assert-Startup {
    param([bool]$Expected, $Before, [string]$InstallDir)
    $after = Get-StartupSnapshot
    if (-not $Expected) {
        Test-SameSnapshot -Expected $Before -Actual $after -Label 'Startup registration'
        Write-Host '  Startup registration unchanged.'
        return
    }
    $expectedValue = '"' + (Join-Path $InstallDir 'nova-player.exe') + '"'
    Assert-True ($after.Run -ceq $expectedValue) "Startup Run value is '$($after.Run)', expected '$expectedValue'."
    Write-Host '  Per-user startup Run value registered.'
}

function Add-LaunchNativeMethods {
    Add-Type -AssemblyName System.Windows.Forms
    Add-Type -Namespace NovaInstallerSmoke -Name Native -MemberDefinition @'
using System;
using System.Runtime.InteropServices;
namespace NovaInstallerSmoke
{
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT
    {
        public int Left;
        public int Top;
        public int Right;
        public int Bottom;
    }
    public static class Native
    {
        [DllImport("user32.dll")]
        public static extern bool SetWindowPos(IntPtr hWnd, IntPtr hWndInsertAfter, int X, int Y, int cx, int cy, uint uFlags);
        [DllImport("user32.dll")]
        public static extern bool GetWindowRect(IntPtr hWnd, out RECT rect);
    }
}
'@
}

function Start-AndCloseInstalledApp {
    param([string]$Exe, [string]$AppData, [string]$LocalAppData)
    Add-LaunchNativeMethods
    $display = @([System.Windows.Forms.Screen]::AllScreens) | Where-Object {
        ($_.DeviceName -replace '^\\\\\.\\', '') -ieq 'DISPLAY2'
    } | Select-Object -First 1
    Assert-True ($null -ne $display) 'DISPLAY2 is unavailable. No other display will be used.'

    New-Item -ItemType Directory -Path $AppData, $LocalAppData -Force | Out-Null
    $startInfo = New-Object System.Diagnostics.ProcessStartInfo
    $startInfo.FileName = $Exe
    $startInfo.WorkingDirectory = Split-Path -Parent $Exe
    $startInfo.UseShellExecute = $false
    $startInfo.EnvironmentVariables['APPDATA'] = $AppData
    $startInfo.EnvironmentVariables['LOCALAPPDATA'] = $LocalAppData
    foreach ($name in @('NOVA_MPV', 'NOVA_YTDLP', 'NOVA_RQBIT')) {
        $startInfo.EnvironmentVariables.Remove($name) | Out-Null
    }
    $process = [Diagnostics.Process]::Start($startInfo)
    try {
        $deadline = (Get-Date).AddSeconds($script:LaunchTimeoutSeconds)
        $handle = [IntPtr]::Zero
        do {
            $process.Refresh()
            Assert-True (-not $process.HasExited) "Installed app exited before opening a window (exit $($process.ExitCode))."
            $handle = $process.MainWindowHandle
            if ($handle -ne [IntPtr]::Zero -and $process.MainWindowTitle -like 'Nova Player*') { break }
            $handle = [IntPtr]::Zero
            Start-Sleep -Milliseconds 100
        } while ((Get-Date) -lt $deadline)
        Assert-True ($handle -ne [IntPtr]::Zero) "No 'Nova Player' window appeared within $script:LaunchTimeoutSeconds seconds."

        $work = $display.WorkingArea
        $width = [math]::Min(1100, $work.Width - 80)
        $height = [math]::Min(760, $work.Height - 80)
        Assert-True ($width -ge 640 -and $height -ge 480) 'DISPLAY2 is too small for the launch check.'
        $x = $work.X + [int][math]::Floor(($work.Width - $width) / 2)
        $y = $work.Y + [int][math]::Floor(($work.Height - $height) / 2)
        Assert-True ([NovaInstallerSmoke.Native]::SetWindowPos($handle, [IntPtr]::Zero, $x, $y, $width, $height, 0x0054)) `
            'Could not move the Nova Player window to DISPLAY2.'
        $rect = New-Object NovaInstallerSmoke.RECT
        Assert-True ([NovaInstallerSmoke.Native]::GetWindowRect($handle, [ref]$rect)) 'Could not read the Nova Player window rectangle.'
        $bounds = $display.Bounds
        Assert-True ($rect.Left -ge $bounds.Left -and $rect.Top -ge $bounds.Top -and $rect.Right -le $bounds.Right -and $rect.Bottom -le $bounds.Bottom) `
            "Nova Player window is outside DISPLAY2: $($rect.Left),$($rect.Top),$($rect.Right),$($rect.Bottom)."
        Write-Host "  PID $($process.Id), title '$($process.MainWindowTitle)', DISPLAY2 rect $($rect.Left),$($rect.Top),$($rect.Right),$($rect.Bottom)."
    }
    finally {
        if (-not $process.HasExited) {
            $process.CloseMainWindow() | Out-Null
            if (-not $process.WaitForExit(10000)) {
                Write-Warning "Installed app PID $($process.Id) did not close gracefully; stopping only that process."
                $process.Kill()
                $process.WaitForExit(5000) | Out-Null
            }
        }
        $process.Dispose()
    }
    Write-Host '  Installed app closed.'
}

$tempRoot = $null
$installDir = $null
$uninstaller = $null
$installStarted = $false
$uninstallAttempted = $false
$settingsExisted = $false
$settingsBackup = $null
$settingsBefore = $null
$associationBefore = $null
$startupBefore = $null
$uninstallEntry = $null
$failure = $null
$exitCode = 1

try {
    Assert-True ([Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT) 'This smoke test requires Windows.'
    Assert-True (-not [string]::IsNullOrWhiteSpace($env:TEMP)) 'TEMP is not set.'
    Assert-True (-not [string]::IsNullOrWhiteSpace($env:APPDATA)) 'APPDATA is not set.'
    if ($ExpectedVersion -and $ExpectedVersion -notmatch '^\d+\.\d+\.\d+(?:\.\d+)?$') {
        throw '-ExpectedVersion must be numeric, such as 0.2.0 or 0.2.0.1.'
    }

    Assert-True (Test-Path -LiteralPath $Setup -PathType Leaf) "Setup file not found: $Setup"
    $Setup = [IO.Path]::GetFullPath($Setup)
    $setupHash = (Get-FileHash -LiteralPath $Setup -Algorithm SHA256).Hash.ToUpperInvariant()
    $setupSize = (Get-Item -LiteralPath $Setup).Length
    Write-Step 'Setup artifact'
    Write-Host "  Path: $Setup"
    Write-Host "  Size: $setupSize bytes"
    Write-Host "  SHA256: $setupHash"
    Assert-Version -Path $Setup -Label 'Setup' -Required

    $running = @(Get-Process -Name 'nova-player' -ErrorAction SilentlyContinue)
    Assert-True ($running.Count -eq 0) ('Close Nova Player before running this test. Running PIDs: ' + (($running | ForEach-Object Id) -join ','))
    $existingInstalls = @(Get-NovaUninstallEntries)
    Assert-True ($existingInstalls.Count -eq 0) ('An existing Nova Player installation is registered. Uninstall it before running this test: ' + (($existingInstalls | ForEach-Object Path) -join ', '))
    if ($Associate) { Test-NoNovaAssociationRegistration }
    if ($Startup) {
        Assert-True ($null -eq (Get-RegistryValue -Path $script:RunPath -Name 'NovaPlayer')) `
            '-Startup requires an unregistered NovaPlayer Run value.'
    }

    $tempRoot = Join-Path ([IO.Path]::GetTempPath()) ('nova-installer-smoke-' + [guid]::NewGuid().ToString('N'))
    $installDir = Join-Path $tempRoot 'install'
    $uninstaller = Join-Path $installDir 'unins000.exe'
    $settingsDir = Join-Path $env:APPDATA 'nova-player'
    $settingsBackup = Join-Path $tempRoot 'settings-backup'
    $associationBefore = Get-AssociationSnapshot
    $startupBefore = Get-StartupSnapshot
    $settingsExisted = Test-Path -LiteralPath $settingsDir -PathType Container
    $settingsBefore = Get-DirectoryFingerprint -Path $settingsDir
    New-Item -ItemType Directory -Path $tempRoot -Force | Out-Null
    if ($settingsExisted) { Copy-Item -LiteralPath $settingsDir -Destination $settingsBackup -Recurse -Force }
    Write-Host "  Settings fingerprint: $settingsBefore"

    $tasks = 'bundledtools'
    if ($Associate) { $tasks += ',associate' }
    if ($Startup) { $tasks += ',startup' }
    $arguments = @(
        '/CURRENTUSER',
        '/VERYSILENT',
        '/SUPPRESSMSGBOXES',
        '/NORESTART',
        '/NOICONS',
        "/TASKS=$tasks",
        "/DIR=$installDir"
    )
    Write-Step 'Silent per-user install'
    Write-Host "  Tasks: $tasks"
    Write-Host "  Directory: $installDir"
    $installStarted = $true
    Invoke-SilentProcess -FilePath $Setup -Arguments $arguments -TimeoutSeconds $script:InstallTimeoutSeconds

    Write-Step 'Installed payload'
    Assert-True (Test-Path -LiteralPath $installDir -PathType Container) "Install directory was not created: $installDir"
    $installedFiles = @(Get-ChildItem -LiteralPath $installDir -Recurse -File -Force)
    $installedBytes = ($installedFiles | Measure-Object -Property Length -Sum).Sum
    Assert-True ($installedFiles.Count -ge 38 -and $installedFiles.Count -le 50) `
        "Expected about 42 installed files (accepted range 38-50), found $($installedFiles.Count)."
    Write-Host "  Files: $($installedFiles.Count)"
    Write-Host "  Bytes: $installedBytes"

    $requiredFiles = @('nova-player.exe', 'tools\ffmpeg.exe', 'tools\ffprobe.exe', 'tools\mpv.exe', 'tools\yt-dlp.exe', 'tools\rqbit.exe')
    foreach ($relative in $requiredFiles) {
        Assert-True (Test-Path -LiteralPath (Join-Path $installDir $relative) -PathType Leaf) "Missing installed file: $relative"
    }
    Write-Host '  Bundled tools: FFmpeg/ffprobe, mpv, yt-dlp and rqbit present.'

    $appExe = Join-Path $installDir 'nova-player.exe'
    Assert-Version -Path $appExe -Label 'Installed app'
    $pe = Get-PeSubsystem -Path $appExe
    Assert-True ($pe.Machine -eq '0x8664') "Installed app is not x64: machine $($pe.Machine)."
    Assert-True ($pe.Subsystem -eq 2) "Installed app PE subsystem is $($pe.Subsystem), expected 2 (GUI)."
    Write-Host "  PE: machine $($pe.Machine), subsystem $($pe.Subsystem)."

    $rqbit = Join-Path $installDir 'tools\rqbit.exe'
    $rqbitHash = (Get-FileHash -LiteralPath $rqbit -Algorithm SHA256).Hash.ToUpperInvariant()
    Assert-True ($rqbitHash -ceq $script:PinnedRqbitSha256) "rqbit SHA256 mismatch: expected $script:PinnedRqbitSha256, found $rqbitHash."
    Write-Host "  rqbit SHA256: $rqbitHash"

    Assert-Associations -Expected $Associate.IsPresent -Before $associationBefore
    Assert-Startup -Expected $Startup.IsPresent -Before $startupBefore -InstallDir $installDir
    $uninstallEntries = @(Get-NovaUninstallEntries | Where-Object {
        [IO.Path]::GetFullPath([string]$_.InstallLocation).TrimEnd('\') -ieq $installDir.TrimEnd('\')
    })
    Assert-True ($uninstallEntries.Count -eq 1) "Expected one per-user uninstall entry for $installDir, found $($uninstallEntries.Count)."
    $uninstallEntry = $uninstallEntries[0].Path
    if ($ExpectedVersion) {
        Assert-True (Test-VersionMatch -Actual ([string]$uninstallEntries[0].DisplayVersion) -Expected $ExpectedVersion) `
            "Uninstall entry version '$($uninstallEntries[0].DisplayVersion)' does not match '$ExpectedVersion'."
    }

    if ($Launch) {
        Write-Step 'Installed app launch on DISPLAY2'
        Write-Host '  --help skipped: Nova Player has no help mode and would open the GUI.'
        Start-AndCloseInstalledApp -Exe $appExe -AppData (Join-Path $tempRoot 'appdata') -LocalAppData (Join-Path $tempRoot 'localappdata')
    } else {
        Write-Host '[SKIP] GUI launch not requested. --help is not safe because Nova Player has no help mode.'
    }

    Write-Step 'Silent uninstall'
    Assert-True (Test-Path -LiteralPath $uninstaller -PathType Leaf) "Uninstaller not found: $uninstaller"
    $uninstallAttempted = $true
    Invoke-SilentProcess -FilePath $uninstaller -Arguments @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART') -TimeoutSeconds $script:UninstallTimeoutSeconds

    Assert-True (Wait-PathRemoval -Path $installDir) "Uninstaller left the install directory: $installDir"
    Assert-True (-not (Test-Path -LiteralPath $uninstallEntry)) "Uninstaller left its registry entry: $uninstallEntry"
    $settingsAfter = Get-DirectoryFingerprint -Path $settingsDir
    if ($settingsAfter -cne $settingsBefore) {
        Restore-Settings -Path $settingsDir -Backup $settingsBackup -Existed $settingsExisted
        throw "Uninstaller changed settings. Before=$settingsBefore After=$settingsAfter. Settings were restored from the test backup."
    }
    Write-Host "  Settings preserved: $settingsAfter"
    Assert-Associations -Expected $false -Before $associationBefore
    Assert-Startup -Expected $false -Before $startupBefore -InstallDir $installDir
    if ($Associate) {
        Test-NoNovaAssociationRegistration
        Write-Host '  Nova association registration removed.'
    }
    Write-Host '  Install directory and uninstall entry removed.'
    $exitCode = 0
}
catch {
    $failure = $_
    Write-Host "Installer smoke test failed: $($_.Exception.Message)" -ForegroundColor Red
}
finally {
    if ($installStarted -and -not $uninstallAttempted -and $uninstaller -and (Test-Path -LiteralPath $uninstaller -PathType Leaf)) {
        Write-Step 'Cleanup after failure'
        try {
            Invoke-SilentProcess -FilePath $uninstaller -Arguments @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART') -TimeoutSeconds $script:UninstallTimeoutSeconds
            Wait-PathRemoval -Path $installDir | Out-Null
        }
        catch {
            Write-Warning "Cleanup uninstall failed: $($_.Exception.Message)"
            $exitCode = 1
        }
    }

    if ($Associate -and $installStarted) {
        try { Remove-NovaAssociationRegistration }
        catch {
            Write-Warning "Association cleanup failed: $($_.Exception.Message)"
            $exitCode = 1
        }
    }

    if ($Startup -and $installStarted -and $null -eq $startupBefore.Run) {
        if ($null -ne (Get-RegistryValue -Path $script:RunPath -Name 'NovaPlayer')) {
            try {
                Remove-ItemProperty -LiteralPath $script:RunPath -Name 'NovaPlayer' -ErrorAction Stop
                Write-Host '  Startup Run value removed during cleanup.'
            }
            catch {
                Write-Warning "Startup cleanup failed: $($_.Exception.Message)"
                $exitCode = 1
            }
        }
    }

    if ($settingsBefore) {
        try {
            $settingsFinal = Get-DirectoryFingerprint -Path $settingsDir
            if ($settingsFinal -cne $settingsBefore) {
                Restore-Settings -Path $settingsDir -Backup $settingsBackup -Existed $settingsExisted
                Write-Warning 'Settings changed during the test and were restored from the test backup.'
                $exitCode = 1
            }
        }
        catch {
            Write-Warning "Settings verification/restore failed: $($_.Exception.Message)"
            $exitCode = 1
        }
    }

    if ($tempRoot -and (Test-Path -LiteralPath $tempRoot)) {
        try {
            Remove-Item -LiteralPath $tempRoot -Recurse -Force
            Write-Host "  Temporary directory removed: $tempRoot"
        }
        catch {
            Write-Warning "Temporary directory cleanup failed: $($_.Exception.Message)"
            $exitCode = 1
        }
    }
}

if ($failure -or $exitCode -ne 0) { exit 1 }
Write-Host ''
Write-Host 'Installer smoke test: PASS'
exit 0

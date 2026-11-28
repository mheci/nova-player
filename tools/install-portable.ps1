<#
.SYNOPSIS
  Non-admin portable install / uninstall for the staged Nova Player release.

.DESCRIPTION
  Installs dist\NovaPlayer-<version>\ (or a zip, or -Source) into
  %LOCALAPPDATA%\Programs\NovaPlayer, verifies the EXE SHA256 and size,
  copies the release files, creates per-user Start Menu / optional desktop
  shortcuts via WScript.Shell, and prints actionable optional-dependency
  notes. It makes no registry writes unless -RegisterUninstall is passed,
  never touches media or %APPDATA%\nova-player, and needs no admin rights.
  -Uninstall removes only this install directory and shortcuts pointing at
  it; settings are kept unless -RemoveSettings is passed.

.EXAMPLE
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools\install-portable.ps1 -WhatIf

.EXAMPLE
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools\install-portable.ps1 -Source .\dist\NovaPlayer-0.1.0.zip -ExpectedHash <sha256> -DesktopShortcut

.EXAMPLE
  powershell.exe -NoProfile -ExecutionPolicy Bypass -File tools\install-portable.ps1 -Uninstall -WhatIf
#>
[CmdletBinding(SupportsShouldProcess = $true, ConfirmImpact = 'Medium')]
param(
    [string]$Source,
    [string]$ExpectedHash,
    [long]$ExpectedSize,
    [switch]$NoShortcut,
    [switch]$DesktopShortcut,
    [switch]$RegisterUninstall,
    [switch]$Force,
    [switch]$DryRun,
    [switch]$Uninstall,
    [switch]$RemoveSettings
)

$ErrorActionPreference = 'Stop'

function Write-Step {
    param([string]$Message)
    Write-Host "==> $Message"
}

# -DryRun must not set $WhatIfPreference: in Windows PowerShell 5.1 that also
# turns provider property reads into what-if operations and breaks Get-Item.
function Test-Step {
    param([string]$Target, [string]$Action)
    if ($DryRun) {
        Write-Host "What if: Performing the operation `"$Action`" on target `"$Target`"."
        return $false
    }
    return $PSCmdlet.ShouldProcess($Target, $Action)
}

function Assert-NovaTarget {
    param([string]$Path)
    if ([string]::IsNullOrWhiteSpace($Path)) {
        throw 'Refusing to operate on an empty path.'
    }
    $full = [System.IO.Path]::GetFullPath($Path).TrimEnd([char[]]@('\', '/'))
    $root = [System.IO.Path]::GetPathRoot($full).TrimEnd([char[]]@('\', '/'))
    $forbidden = @(
        $root,
        $env:USERPROFILE.TrimEnd([char[]]@('\', '/')),
        $env:LOCALAPPDATA.TrimEnd([char[]]@('\', '/')),
        (Join-Path $env:LOCALAPPDATA 'Programs').TrimEnd([char[]]@('\', '/'))
    )
    if ($forbidden -contains $full) {
        throw "Refusing to operate on a shared directory: $full"
    }
}

function Get-ExeInfo {
    param([string]$Path)
    $file = Get-Item -LiteralPath $Path -ErrorAction Stop
    return [pscustomobject]@{
        Path = $file.FullName
        Hash = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToUpperInvariant()
        Size = [long]$file.Length
    }
}

function Get-ZipExeInfo {
    param([string]$ZipPath)
    # Hash the EXE inside the archive without extracting anything (works in -DryRun too).
    Add-Type -AssemblyName System.IO.Compression.FileSystem -ErrorAction SilentlyContinue
    $zip = [System.IO.Compression.ZipFile]::OpenRead($ZipPath)
    try {
        $entry = $null
        foreach ($candidate in $zip.Entries) {
            $flat = $candidate.FullName.Replace('\', '/')
            if ($flat -eq 'nova-player.exe' -or $flat -like '*/nova-player.exe') {
                $entry = $candidate
                break
            }
        }
        if ($null -eq $entry) { throw "Archive has no nova-player.exe: $ZipPath" }
        $stream = $entry.Open()
        try {
            $sha = [System.Security.Cryptography.SHA256]::Create()
            try {
                $bytes = $sha.ComputeHash($stream)
                $hash = ([System.BitConverter]::ToString($bytes)).Replace('-', '')
            } finally { $sha.Dispose() }
        } finally { $stream.Dispose() }
        return [pscustomobject]@{
            Hash = $hash.ToUpperInvariant()
            Size = [long]$entry.Length
        }
    } finally { $zip.Dispose() }
}

function Find-NovaTool {
    param(
        [string]$Name,
        [string]$EnvVar,
        [string]$Hint,
        [string]$StageDir,
        [string]$TargetDir
    )

    $cmd = Get-Command $Name -CommandType Application -ErrorAction SilentlyContinue
    if ($null -ne $cmd) {
        return [pscustomobject]@{ Name = $Name; Found = $true; Path = $cmd.Source; Via = 'PATH'; Hint = $Hint }
    }

    if (-not [string]::IsNullOrWhiteSpace($EnvVar)) {
        $envPath = [Environment]::GetEnvironmentVariable($EnvVar, 'Process')
        if (-not [string]::IsNullOrWhiteSpace($envPath) -and (Test-Path -LiteralPath $envPath -PathType Leaf)) {
            return [pscustomobject]@{ Name = $Name; Found = $true; Path = $envPath; Via = $EnvVar; Hint = $Hint }
        }
    }

    $shortName = $Name -replace '\.(exe)?$', ''
    $bases = @()
    if (-not [string]::IsNullOrWhiteSpace($StageDir)) { $bases += $StageDir }
    if (-not [string]::IsNullOrWhiteSpace($TargetDir)) { $bases += $TargetDir }
    if (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        $bases += (Join-Path $env:LOCALAPPDATA 'Programs')
        $bases += (Join-Path $env:LOCALAPPDATA "Programs\$shortName")
        $bases += (Join-Path $env:LOCALAPPDATA 'Microsoft\WinGet\Links')
    }
    foreach ($key in @('ProgramFiles', 'ProgramFiles(x86)', 'ProgramW6432')) {
        $base = [Environment]::GetEnvironmentVariable($key, 'Process')
        if (-not [string]::IsNullOrWhiteSpace($base)) { $bases += $base; $bases += (Join-Path $base $shortName) }
    }
    if (-not [string]::IsNullOrWhiteSpace($env:USERPROFILE)) { $bases += (Join-Path $env:USERPROFILE 'scoop\shims') }
    if (-not [string]::IsNullOrWhiteSpace($env:ProgramData)) { $bases += (Join-Path $env:ProgramData 'chocolatey\bin') }

    foreach ($base in ($bases | Select-Object -Unique)) {
        foreach ($relative in @($Name, (Join-Path $shortName $Name))) {
            $candidate = Join-Path $base $relative
            if (Test-Path -LiteralPath $candidate -PathType Leaf) {
                return [pscustomobject]@{ Name = $Name; Found = $true; Path = $candidate; Via = 'common path'; Hint = $Hint }
            }
        }
    }
    return [pscustomobject]@{ Name = $Name; Found = $false; Path = ''; Via = ''; Hint = $Hint }
}

function Write-DependencyReport {
    param([string]$StageDir, [string]$TargetDir)
    Write-Host ''
    Write-Step 'Optional runtime dependencies (not bundled by tools/build.ps1)'
    $checks = @(
        (Find-NovaTool 'ffmpeg.exe'  '' 'native playback needs ffmpeg.exe; install: winget install --id Gyan.FFmpeg' $StageDir $TargetDir)
        (Find-NovaTool 'ffprobe.exe' '' 'native metadata needs ffprobe.exe; install: winget install --id Gyan.FFmpeg' $StageDir $TargetDir)
        (Find-NovaTool 'mpv.exe'     'NOVA_MPV'    'mpv backend is optional; install: winget install --id shinchiro.mpv, or set NOVA_MPV / Settings > Backend' $StageDir $TargetDir)
        (Find-NovaTool 'yt-dlp.exe'  'NOVA_YTDLP'  'URL playback is optional; install: winget install --id yt-dlp, or set NOVA_YTDLP / Settings > Backend' $StageDir $TargetDir)
    )
    foreach ($check in $checks) {
        if ($check.Found) {
            Write-Host ('  [ok]      {0,-11} {1} ({2})' -f $check.Name, $check.Path, $check.Via)
        } else {
            Write-Host ('  [missing] {0,-11} {1}' -f $check.Name, $check.Hint)
        }
    }
    Write-Host '  Local file playback works without mpv/yt-dlp; close and reopen Nova Player after changing PATH.'
}

function Test-ShortcutPointsTo {
    param([string]$Path, [string]$TargetDir)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { return $false }
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut($Path)
    $target = [string]$shortcut.TargetPath
    if ([string]::IsNullOrWhiteSpace($target)) { return $false }
    return $target.StartsWith(($TargetDir + '\'), [System.StringComparison]::OrdinalIgnoreCase)
}

function New-NovaShortcut {
    param([string]$Path, [string]$TargetExe, [string]$WorkDir)
    $icon = Join-Path $WorkDir 'assets\nova.ico'
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut($Path)
    $shortcut.TargetPath = $TargetExe
    $shortcut.WorkingDirectory = $WorkDir
    $shortcut.Arguments = ''
    $shortcut.Description = 'Nova Player (portable)'
    if (Test-Path -LiteralPath $icon -PathType Leaf) { $shortcut.IconLocation = $icon }
    $shortcut.Save()
}

# ---------------------------------------------------------------- paths

if ([string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) { throw 'LOCALAPPDATA is not set; cannot choose a per-user install directory.' }
if ([string]::IsNullOrWhiteSpace($env:APPDATA)) { throw 'APPDATA is not set; cannot locate Nova Player settings.' }

$root = Split-Path -Parent $PSScriptRoot
$targetDir = Join-Path $env:LOCALAPPDATA 'Programs\NovaPlayer'
$targetExe = Join-Path $targetDir 'nova-player.exe'
$markerPath = Join-Path $targetDir '.nova-install.json'
$settingsDir = Join-Path $env:APPDATA 'nova-player'
$uninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\NovaPlayer'
$startMenuDir = [Environment]::GetFolderPath('Programs')
if ([string]::IsNullOrWhiteSpace($startMenuDir)) { $startMenuDir = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs' }
$desktopDir = [Environment]::GetFolderPath('DesktopDirectory')
if ([string]::IsNullOrWhiteSpace($desktopDir)) { $desktopDir = Join-Path $env:USERPROFILE 'Desktop' }
$startLink = Join-Path $startMenuDir 'Nova Player.lnk'
$desktopLink = Join-Path $desktopDir 'Nova Player.lnk'

Assert-NovaTarget -Path $targetDir

# ---------------------------------------------------------------- uninstall

if ($Uninstall) {
    Write-Step "Uninstall target: $targetDir"
    if (-not (Test-Path -LiteralPath $targetDir -PathType Container)) {
        Write-Host 'No Nova Player install found there; nothing removed.'
        return
    }

    $marker = $null
    if (Test-Path -LiteralPath $markerPath -PathType Leaf) {
        try { $marker = Get-Content -LiteralPath $markerPath -Raw | ConvertFrom-Json } catch { Write-Warning "Could not read install marker: $($_.Exception.Message)" }
    }
    if ($null -eq $marker -and -not $Force) {
        throw "No Nova Player marker at $markerPath; refusing to delete an unknown directory. Use -Force only if you are certain it is this app."
    }

    if (-not $Force -and -not $WhatIfPreference -and -not $DryRun) {
        $answer = Read-Host "Delete Nova Player from $targetDir ? Type YES to continue"
        if ($answer -ne 'YES') { Write-Host 'Uninstall cancelled.'; return }
    }

    if (Test-Step -Target $targetDir -Action 'Remove Nova Player install directory') {
        Remove-Item -LiteralPath $targetDir -Recurse -Force
        Write-Host "Removed $targetDir"
    }

    foreach ($link in @($startLink, $desktopLink)) {
        if (Test-Path -LiteralPath $link -PathType Leaf) {
            if (-not (Test-ShortcutPointsTo -Path $link -TargetDir $targetDir)) {
                Write-Host "Left unrelated shortcut untouched: $link"
            } elseif (Test-Step -Target $link -Action 'Remove Nova Player shortcut') {
                Remove-Item -LiteralPath $link -Force
                Write-Host "Removed $link"
            }
        }
    }

    if (Test-Path -LiteralPath $uninstallKey) {
        $registered = (Get-ItemProperty -LiteralPath $uninstallKey -Name InstallLocation -ErrorAction SilentlyContinue).InstallLocation
        if ([string]::IsNullOrWhiteSpace($registered) -or $registered -eq $targetDir) {
            if (Test-Step -Target $uninstallKey -Action 'Remove per-user uninstall entry') {
                Remove-Item -LiteralPath $uninstallKey -Recurse -Force
            }
        } else {
            Write-Host "Left unrelated uninstall entry (InstallLocation = $registered)."
        }
    }

    if ($RemoveSettings) {
        $settingsFull = [System.IO.Path]::GetFullPath($settingsDir).TrimEnd([char[]]@('\', '/'))
        $appDataFull = [System.IO.Path]::GetFullPath($env:APPDATA).TrimEnd([char[]]@('\', '/'))
        if (-not $settingsFull.StartsWith(($appDataFull + '\'), [System.StringComparison]::OrdinalIgnoreCase)) {
            throw "Refusing to delete an unexpected settings path: $settingsFull"
        }
        if (Test-Path -LiteralPath $settingsDir -PathType Container) {
            if (Test-Step -Target $settingsDir -Action 'Delete Nova Player settings and logs') {
                Remove-Item -LiteralPath $settingsDir -Recurse -Force
                Write-Host "Removed $settingsDir"
            }
        }
    } else {
        Write-Host "Settings and logs kept at $settingsDir (pass -RemoveSettings to delete them)."
    }
    return
}

# ---------------------------------------------------------------- source

Write-Step 'Locating release source'
$tempDir = $null
$stageDir = $null
$sourceKind = ''
try {
    if ([string]::IsNullOrWhiteSpace($Source)) {
        $dist = Join-Path $root 'dist'
        $staged = Get-ChildItem -LiteralPath $dist -Directory -Filter 'NovaPlayer-*' -ErrorAction SilentlyContinue |
            Sort-Object Name -Descending | Select-Object -First 1
        if ($null -ne $staged) {
            $Source = $staged.FullName
        } else {
            $zip = Get-ChildItem -LiteralPath $dist -File -Filter 'NovaPlayer-*.zip' -ErrorAction SilentlyContinue |
                Sort-Object LastWriteTime -Descending | Select-Object -First 1
            if ($null -ne $zip) { $Source = $zip.FullName }
        }
        if ([string]::IsNullOrWhiteSpace($Source)) {
            throw "No staged release found in $dist. Run tools\build.ps1 first or pass -Source."
        }
    }

    if (-not (Test-Path -LiteralPath $Source)) { throw "Source not found: $Source" }
    $item = Get-Item -LiteralPath $Source

    if ($item.PSIsContainer) {
        $exe = Join-Path $item.FullName 'nova-player.exe'
        if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) { throw "No nova-player.exe in $($item.FullName)" }
        $sourceKind = 'directory'
        $stageDir = $item.FullName
        $exeInfo = Get-ExeInfo -Path $exe
    } elseif ($item.Extension -ieq '.zip') {
        $sourceKind = 'zip'
        $exeInfo = Get-ZipExeInfo -ZipPath $item.FullName
    } elseif ($item.Name -ieq 'nova-player.exe') {
        $sourceKind = 'exe'
        $stageDir = $item.DirectoryName
        $exeInfo = Get-ExeInfo -Path $item.FullName
    } else {
        throw "Unsupported -Source (expected a directory, .zip, or nova-player.exe): $Source"
    }

    Write-Host "  Source: $Source ($sourceKind)"
    Write-Host "  EXE SHA256: $($exeInfo.Hash)"
    Write-Host "  EXE size  : $($exeInfo.Size) bytes"

    if (-not [string]::IsNullOrWhiteSpace($ExpectedHash)) {
        $wanted = (($ExpectedHash -replace '[^0-9A-Fa-f]', '').ToUpperInvariant())
        if ($wanted.Length -ne 64) { throw '-ExpectedHash must be a 64-character SHA256 hex string.' }
        if ($wanted -ne $exeInfo.Hash) {
            throw "SHA256 mismatch: expected $wanted, found $($exeInfo.Hash)."
        }
        Write-Host '  Expected hash matches.'
    }
    if ($ExpectedSize -gt 0 -and $exeInfo.Size -ne $ExpectedSize) {
        throw "Size mismatch: expected $ExpectedSize, found $($exeInfo.Size) bytes."
    }

    $version = 'unknown'
    $leaf = Split-Path -Leaf $Source
    if ($leaf -match '^NovaPlayer-(.+?)(\.zip)?$') {
        $version = $Matches[1]
    } else {
        $manifest = Join-Path $root 'Cargo.toml'
        if (Test-Path -LiteralPath $manifest -PathType Leaf) {
            $raw = Get-Content -LiteralPath $manifest -Raw
            if ($raw -match '(?m)^version\s*=\s*"([^"]+)"') { $version = $Matches[1] }
        }
    }
    Write-Host "  Version: $version"

    # ---------------------------------------------------------------- backup

    if (Test-Path -LiteralPath $targetDir) {
        if (-not (Test-Path -LiteralPath $targetDir -PathType Container)) {
            throw "Install path exists but is not a directory: $targetDir"
        }
        $stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
        $backup = "$targetDir.backup-$stamp"
        if (Test-Path -LiteralPath $backup) { throw "Backup path already exists: $backup" }
        if (Test-Step -Target $targetDir -Action "Back up existing install to $backup") {
            Move-Item -LiteralPath $targetDir -Destination $backup
            Write-Host "  Previous install backed up to $backup"
        }
    }

    if (-not (Test-Path -LiteralPath $targetDir)) {
        if (Test-Step -Target $targetDir -Action 'Create install directory') {
            New-Item -ItemType Directory -Path $targetDir -Force | Out-Null
        }
    }

    if ($sourceKind -eq 'zip') {
        $tempDir = Join-Path ([System.IO.Path]::GetTempPath()) ('nova-portable-' + [guid]::NewGuid().ToString('N'))
        if (Test-Step -Target $tempDir -Action 'Expand release archive into temp') {
            Expand-Archive -LiteralPath $item.FullName -DestinationPath $tempDir -Force
            $foundExe = Get-ChildItem -LiteralPath $tempDir -Filter 'nova-player.exe' -File -Recurse | Select-Object -First 1
            if ($null -eq $foundExe) { throw "Expanded archive has no nova-player.exe: $($item.FullName)" }
            $stageDir = $foundExe.DirectoryName
        }
    }

    # ---------------------------------------------------------------- copy

    if ($null -ne $stageDir -and (Test-Step -Target $targetDir -Action 'Copy release files')) {
        foreach ($name in @('nova-player.exe', 'README.md', 'LICENSE.txt', 'NOTICE', 'THIRD-PARTY.md', 'assets', 'docs')) {
            $from = Join-Path $stageDir $name
            if (Test-Path -LiteralPath $from) {
                Copy-Item -LiteralPath $from -Destination $targetDir -Recurse -Force
            } elseif ($name -ne 'nova-player.exe') {
                Write-Warning "Staged release is missing $name; skipped."
            }
        }

        $installed = Get-ExeInfo -Path $targetExe
        if ($installed.Hash -ne $exeInfo.Hash -or $installed.Size -ne $exeInfo.Size) {
            throw "Copied EXE does not match the source (hash or size). Install directory: $targetDir"
        }
        Write-Host "  Copied EXE verified: $($installed.Hash), $($installed.Size) bytes"

        $marker = [ordered]@{
            product     = 'Nova Player (portable)'
            version     = $version
            installedUtc = (Get-Date).ToUniversalTime().ToString('o')
            source      = $Source
            exeSha256   = $exeInfo.Hash
            exeSize     = $exeInfo.Size
            installDir  = $targetDir
        }
        Set-Content -LiteralPath $markerPath -Value ($marker | ConvertTo-Json) -Encoding UTF8
    }

    # ---------------------------------------------------------------- shortcuts

    if ($NoShortcut -and $DesktopShortcut) { Write-Warning '-DesktopShortcut ignored because -NoShortcut was passed.' }
    if (-not $NoShortcut) {
        $links = @($startLink)
        if ($DesktopShortcut) { $links += $desktopLink }
        foreach ($link in $links) {
            $parent = Split-Path -Parent $link
            if (-not (Test-Path -LiteralPath $parent -PathType Container)) {
                if (Test-Step -Target $parent -Action 'Create shortcut folder') {
                    New-Item -ItemType Directory -Path $parent -Force | Out-Null
                }
            }
            if (Test-Path -LiteralPath $link -PathType Leaf) {
                if (Test-ShortcutPointsTo -Path $link -TargetDir $targetDir) {
                    if (-not $Force) {
                        Write-Host "  Shortcut already points at this install: $link"
                        continue
                    }
                } else {
                    if (-not $Force) { throw "A different shortcut exists at $link; use -Force to replace it." }
                    $backupLink = "$link.bak-$(Get-Date -Format 'yyyyMMdd-HHmmss')"
                    if (Test-Step -Target $link -Action "Back up existing shortcut to $backupLink") {
                        Copy-Item -LiteralPath $link -Destination $backupLink -Force
                    }
                }
            }
            if (Test-Step -Target $link -Action 'Create Nova Player shortcut') {
                New-NovaShortcut -Path $link -TargetExe $targetExe -WorkDir $targetDir
                Write-Host "  Shortcut: $link"
            }
        }
    } else {
        Write-Host '  Shortcuts skipped (-NoShortcut).'
    }

    # ---------------------------------------------------------------- uninstall entry

    if ($RegisterUninstall) {
        if (Test-Step -Target $uninstallKey -Action 'Register per-user uninstall entry') {
            $psExe = Join-Path $PSHOME 'powershell.exe'
            if ($PSVersionTable.PSEdition -eq 'Core') { $psExe = Join-Path $PSHOME 'pwsh.exe' }
            if (-not (Test-Path -LiteralPath $psExe)) { $psExe = 'powershell.exe' }
            $uninstallString = '"' + $psExe + '" -NoProfile -ExecutionPolicy Bypass -File "' + $PSCommandPath + '" -Uninstall -Force'
            if (-not (Test-Path -LiteralPath $uninstallKey)) { New-Item -Path $uninstallKey -Force | Out-Null }
            Set-ItemProperty -LiteralPath $uninstallKey -Name DisplayName -Value 'Nova Player (portable)'
            Set-ItemProperty -LiteralPath $uninstallKey -Name DisplayVersion -Value $version
            Set-ItemProperty -LiteralPath $uninstallKey -Name DisplayIcon -Value $targetExe
            Set-ItemProperty -LiteralPath $uninstallKey -Name InstallLocation -Value $targetDir
            Set-ItemProperty -LiteralPath $uninstallKey -Name UninstallString -Value $uninstallString
            Set-ItemProperty -LiteralPath $uninstallKey -Name NoModify -Value 1
            Set-ItemProperty -LiteralPath $uninstallKey -Name NoRepair -Value 1
            Set-ItemProperty -LiteralPath $uninstallKey -Name EstimatedSize -Value ([int]($exeInfo.Size / 1KB) + 32)
            Write-Host "  Registered HKCU uninstall entry: $uninstallKey"
        }
    } else {
        Write-Host '  No registry writes (-RegisterUninstall not passed).'
    }

    Write-Host ''
    Write-Host "Install directory: $targetDir"
    Write-Host "Settings (untouched): $settingsDir"
    Write-Host 'Uninstall later: run this script with -Uninstall (add -RemoveSettings to delete settings).'
    Write-DependencyReport -StageDir $stageDir -TargetDir $targetDir
} finally {
    if (-not [string]::IsNullOrWhiteSpace($tempDir) -and (Test-Path -LiteralPath $tempDir)) {
        Remove-Item -LiteralPath $tempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

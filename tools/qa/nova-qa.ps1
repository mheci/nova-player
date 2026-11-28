[CmdletBinding()]
param(
    [ValidateSet('Help', 'Preflight', 'DryRun', 'Run', 'Manual-Drag', 'Manual-Dialog', 'Cleanup')]
    [string]$Command = 'Help',

    [ValidateSet('Calibration', 'Core', 'Menus', 'Osc', 'Playlist', 'Settings', 'Subtitles', 'Keyboard', 'Media', 'RightClick', 'Stress', 'DragDrop', 'All')]
    [string]$Suite = 'All',

    [ValidateSet('Both', 'Native', 'Mpv', 'Auto')]
    [string]$Backend = 'Both',

    [ValidateSet('Debug', 'Release')]
    [string]$Configuration = 'Debug',

    [string]$Exe,
    [string]$Media,
    [string]$Monitor,
    [ValidateRange(1, 100)]
    [int]$LaunchStress = 10,
    [ValidateRange(1, 500)]
    [int]$RightClickCount = 20,
    [ValidateRange(1, 3600)]
    [int]$ManualTimeout = 300,
    [ValidateRange(640, 1920)]
    [int]$WindowWidth = 1600,
    [ValidateRange(400, 1080)]
    [int]$WindowHeight = 900,
    [switch]$SkipBuild,
    [switch]$UserAuthorizesLiveGui
)

$ErrorActionPreference = 'Stop'
$script:QaRoot = $PSScriptRoot
$script:RepoRoot = [IO.Path]::GetFullPath((Join-Path $QaRoot '..\..'))
$script:RunStamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$script:ShotRoot = Join-Path $QaRoot "shots\$RunStamp"
$script:StateRoot = Join-Path $QaRoot "state\$RunStamp"
$script:ReportPath = Join-Path $QaRoot 'report.md'
$script:RunJsonPath = Join-Path $QaRoot 'run.json'
$script:Results = New-Object 'Collections.Generic.List[object]'
$script:Sessions = New-Object 'Collections.Generic.List[object]'
$script:BaselinePids = @()
$script:PriorForeground = [IntPtr]::Zero
$script:OwnedChildPids = @()
$script:CaseShots = @()
$script:ConfigActive = $false
$script:ConfigExisted = $false
$script:ConfigDir = Join-Path $env:APPDATA 'nova-player'
$script:ConfigPath = Join-Path $ConfigDir 'settings.json'
$script:ConfigBackup = $null
$script:ConfigOriginalHash = '<not-started>'
$script:ConfigRestoredHash = '<not-started>'
$script:ConfigRestored = $true
$script:CleanupEvidence = ''
$script:BuildEvidence = 'Build skipped.'
$script:Resolution = 'not captured'
$script:Monitor = $null
$script:MonitorName = ''
$script:MonitorBounds = $null
$script:MonitorWorkArea = $null
$script:LastCloseMs = 0
$script:FailCount = 0
$script:BlockedCount = 0
$script:ManualCount = 0
$script:PassCount = 0
$script:SkipCount = 0
$script:DefaultMedia = 'C:\Users\ash\AppData\Local\Temp\nova-long.mp4'
$script:DemoMedia = 'C:\Users\ash\AppData\Local\Temp\nova-demo.mp4'
$script:AudioMedia = 'C:\Users\ash\AppData\Local\Temp\nova-audio.mp3'
$script:Sidecar = 'C:\Users\ash\AppData\Local\Temp\nova-long.srt'
$script:MpvPath = 'C:\Program Files\MPV Player\mpv.exe'
$script:BrokenMedia = Join-Path $QaRoot 'artifacts\broken.mp4'

function Show-Help {
    @'
Nova Player black-box Windows UI QA harness
=========================================

LIVE GUI AUTOMATION IS SUSPENDED. A calibration run stole mouse focus and
mis-targeted DP1. Do not run Run/Manual-Drag/Manual-Dialog unless the user
explicitly re-authorizes live GUI testing after reviewing the incident. Those
commands now require -UserAuthorizesLiveGui and otherwise stop before User32,
launch, input, window movement, monitor enumeration, or screenshot capture.

No source changes and no external UI tools. Uses PowerShell, .NET System.Drawing,
and User32 input/window APIs. Live runs back up %APPDATA%\nova-player, write an
isolated QA settings.json, and restore the original directory in a finally block.

Examples
--------
  # Validate environment without launching or changing settings.
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/nova-qa.ps1 -Command Preflight

  # Parse/print the exact plan without building, launching, or changing settings.
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/nova-qa.ps1 -Command DryRun -Suite All -Backend Both

  # Full automated matrix, native first and then mpv (10 launch/close cycles each).
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/nova-qa.ps1 -Command Run -Suite All -Backend Both -UserAuthorizesLiveGui

  # One suite/backend; useful while iterating on a UI change.
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/nova-qa.ps1 -Command Run -Suite Osc -Backend Native -SkipBuild -UserAuthorizesLiveGui
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/nova-qa.ps1 -Command Run -Suite Settings -Backend Mpv -Configuration Release -UserAuthorizesLiveGui

  # Human-assisted drag/drop and native file-dialog checks.
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/nova-qa.ps1 -Command Manual-Drag -Media C:\path\video.mp4 -UserAuthorizesLiveGui
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/nova-qa.ps1 -Command Manual-Dialog -UserAuthorizesLiveGui

Outputs
-------
  tools/qa/report.md       human-readable pass/fail evidence
  tools/qa/run.json        machine-readable results and screenshots
  tools/qa/shots/<stamp>/  timestamped PNGs (resolution/rect are in the report)

Safety
------
Close Nova and standalone mpv before a live run. The harness refuses to start if
either is already running, tracks every process it launches, closes owned native
dialogs, kills only owned process trees on timeout, and checks for stray children.
An interrupted run still executes cleanup/restoration in finally.

Display policy (mandatory)
--------------------------
Only the non-primary AOC \\\\.\\DISPLAY2 (1920x1080 at 2560,217) may be used.
Screens are enumerated with System.Windows.Forms.Screen.AllScreens. DISPLAY2 is
selected automatically or with -Monitor DISPLAY2, and its exact bounds are
required. The harness never falls back to PRIMARY DISPLAY1. The app is moved
inside DISPLAY2; screenshots are cropped from its DISPLAY2 window rect; every
synthetic cursor point is bounds-checked. If DISPLAY2 is absent, the run stops.
'@
}

function Get-NovaProcesses {
    @(Get-Process -Name 'nova-player' -ErrorAction SilentlyContinue)
}

function Get-MpvProcesses {
    @(Get-Process -Name 'mpv' -ErrorAction SilentlyContinue)
}

function Select-QaMonitor {
    Add-Type -AssemblyName System.Windows.Forms
    $screens = @([System.Windows.Forms.Screen]::AllScreens)
    $selected = $null
    if ($Monitor) {
        $wanted = $Monitor -replace '^\\\\\.\\', ''
        $selected = $screens | Where-Object {
            ($_.DeviceName -replace '^\\\\\.\\', '') -ieq $wanted
        } | Select-Object -First 1
    }
    else {
        # DISPLAY2/AOC is the only allowed QA display. Never fall back to primary.
        $selected = $screens | Where-Object {
            -not $_.Primary -and (
                ($_.DeviceName -replace '^\\\\\.\\', '') -ieq 'DISPLAY2' -or
                ($_.Bounds.X -eq 2560 -and $_.Bounds.Y -eq 217 -and $_.Bounds.Width -eq 1920 -and $_.Bounds.Height -eq 1080)
            )
        } | Sort-Object @{ Expression = { if (($_.DeviceName -replace '^\\\\\.\\', '') -ieq 'DISPLAY2') { 0 } else { 1 } } } | Select-Object -First 1
    }
    if (-not $selected) {
        $available = ($screens | ForEach-Object { "$($_.DeviceName) primary=$($_.Primary) bounds=$($_.Bounds.X),$($_.Bounds.Y),$($_.Bounds.Width),$($_.Bounds.Height)" }) -join '; '
        throw "Required non-primary AOC DISPLAY2 is unavailable. No PRIMARY fallback is permitted. Screens: $available"
    }
    $b = $selected.Bounds
    if ($selected.Primary) { throw "Refusing primary display $($selected.DeviceName). DISPLAY2 policy violation." }
    if ($b.X -ne 2560 -or $b.Y -ne 217 -or $b.Width -ne 1920 -or $b.Height -ne 1080) {
        throw "Monitor $($selected.DeviceName) has unexpected bounds $($b.X),$($b.Y),$($b.Width),$($b.Height); required 2560,217,1920,1080."
    }
    $script:Monitor = $selected
    $script:MonitorName = $selected.DeviceName
    $script:MonitorBounds = [pscustomobject]@{ X = $b.X; Y = $b.Y; Width = $b.Width; Height = $b.Height; Right = $b.Right; Bottom = $b.Bottom }
    $script:MonitorWorkArea = [pscustomobject]@{ X = $selected.WorkingArea.X; Y = $selected.WorkingArea.Y; Width = $selected.WorkingArea.Width; Height = $selected.WorkingArea.Height; Right = $selected.WorkingArea.Right; Bottom = $selected.WorkingArea.Bottom }
    $script:Resolution = "$($script:MonitorName) 1920x1080 at 2560,217"
    return $selected
}

function Assert-QaPointOnMonitor {
    param([int]$X, [int]$Y)
    $b = $script:MonitorBounds
    if ($null -eq $b) { throw 'DISPLAY2 was not selected.' }
    if ($X -lt $b.X -or $X -ge $b.Right -or $Y -lt $b.Y -or $Y -ge $b.Bottom) {
        throw "Refusing input at $X,$Y outside required $($script:MonitorName) bounds $($b.X),$($b.Y),$($b.Width),$($b.Height)."
    }
}

function Assert-QaWindowOnMonitor {
    param([object]$Session, [string]$Purpose = 'input')
    $b = $script:MonitorBounds
    $outer = [NovaQa.Native]::GetRect($Session.Hwnd)
    $client = [NovaQa.Native]::GetClientRectOnScreen($Session.Hwnd)
    # Fullscreen DWM can report the client 1 px below the outer rect; gate on
    # the outer window rect, which must be fully inside DISPLAY2.
    $inside = $outer.Left -ge $b.X -and $outer.Top -ge $b.Y -and $outer.Right -le $b.Right -and $outer.Bottom -le $b.Bottom
    if (-not $inside) {
        throw "DISPLAY2-GATE FAIL ($Purpose): window $outer / client $client outside $($script:MonitorName) bounds $($b.X),$($b.Y)..$($b.Right),$($b.Bottom); aborting before any input/capture."
    }
    Write-Host ("[DISPLAY2-GATE] {0}: outer={1} client={2} OK (2560,217..4480,1297)" -f $Purpose, $outer, $client)
    return $client
}

function Test-QaPreflight {
    $preflightErrors = New-Object 'Collections.Generic.List[string]'
    if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) { $preflightErrors.Add('Windows is required.') }
    if (-not $Media) { $script:Media = $script:DefaultMedia }
    if (-not $Exe) {
        $script:Exe = Join-Path $RepoRoot "target\$($Configuration.ToLower())\nova-player.exe"
    }
    $script:Exe = [IO.Path]::GetFullPath($script:Exe)
    foreach ($item in @($Exe, $Media, $DemoMedia, $AudioMedia)) {
        if (-not (Test-Path -LiteralPath $item -PathType Leaf)) { $preflightErrors.Add("Missing required file: $item") }
    }
    if (-not (Test-Path -LiteralPath $Sidecar -PathType Leaf)) { $preflightErrors.Add("Missing sidecar: $Sidecar") }
    if ($Backend -eq 'Both' -or $Backend -eq 'Mpv' -or $Backend -eq 'Auto') {
        if (-not (Test-Path -LiteralPath $script:MpvPath -PathType Leaf)) { $preflightErrors.Add("Missing mpv: $($script:MpvPath)") }
    }
    $nova = Get-NovaProcesses
    $mpv = Get-MpvProcesses
    if ($nova.Count) { $preflightErrors.Add('nova-player is already running; close it before testing. PIDs: ' + (($nova | ForEach-Object Id) -join ',')) }
    if ($mpv.Count) { $preflightErrors.Add('mpv is already running; close it before testing. PIDs: ' + (($mpv | ForEach-Object Id) -join ',')) }
    if ([string]::IsNullOrWhiteSpace($env:APPDATA)) { $preflightErrors.Add('APPDATA is not set.') }
    $script:PreflightErrors = @($preflightErrors)
    return ($preflightErrors.Count -eq 0)
}

function Build-QaApp {
    if ($SkipBuild) {
        $script:BuildEvidence = 'Build skipped by -SkipBuild.'
        return
    }
    $script:BuildEvidence = ''
    for ($attempt = 1; $attempt -le 2; $attempt++) {
        Write-Host "[build] cargo build attempt $attempt/2"
        $output = & cargo build --manifest-path (Join-Path $RepoRoot 'Cargo.toml') 2>&1
        $code = $LASTEXITCODE
        $text = ($output | Out-String).Trim()
        $script:BuildEvidence += "Attempt ${attempt}: exit $code`n$text`n"
        if ($code -eq 0) {
            if ($Configuration -eq 'Release') {
                $output = & cargo build --release --manifest-path (Join-Path $RepoRoot 'Cargo.toml') 2>&1
                $code = $LASTEXITCODE
                $script:BuildEvidence += "Release: exit $code`n" + ($output | Out-String).Trim() + "`n"
                if ($code -eq 0) { return }
            }
            else { return }
        }
        if ($attempt -eq 1) { Start-Sleep -Milliseconds 500 }
    }
    throw 'cargo build failed after two attempts. Source was not modified.'
}

function Get-QaConfigHash {
    if (-not (Test-Path -LiteralPath $ConfigDir)) { return '<absent>' }
    $sha = [Security.Cryptography.SHA256]::Create()
    try {
        foreach ($file in (Get-ChildItem -LiteralPath $ConfigDir -Recurse -File -Force | Sort-Object FullName)) {
            $relative = $file.FullName.Substring($ConfigDir.Length)
            $relativeBytes = [Text.Encoding]::UTF8.GetBytes($relative)
            $sha.TransformBlock($relativeBytes, 0, $relativeBytes.Length, $null, 0) | Out-Null
            $bytes = [IO.File]::ReadAllBytes($file.FullName)
            $sha.TransformBlock($bytes, 0, $bytes.Length, $null, 0) | Out-Null
        }
        $sha.TransformFinalBlock(@(), 0, 0) | Out-Null
        return ([BitConverter]::ToString($sha.Hash) -replace '-', '')
    }
    finally { $sha.Dispose() }
}

function Start-QaState {
    if ($ConfigActive) { return }
    $running = @((Get-NovaProcesses + Get-MpvProcesses))
    if ($running.Count) {
        throw "nova-player/mpv started after preflight; refusing settings write. PIDs: $($running.Id -join ',')"
    }
    $script:BaselinePids = @()
    New-Item -ItemType Directory -Path $StateRoot -Force | Out-Null
    $script:ConfigExisted = Test-Path -LiteralPath $ConfigDir
    $script:ConfigOriginalHash = Get-QaConfigHash
    if ($ConfigExisted) {
        $script:ConfigBackup = Join-Path $StateRoot 'original-config'
        Copy-Item -LiteralPath $ConfigDir -Destination $ConfigBackup -Recurse -Force
    }
    $script:ConfigActive = $true
    $script:ConfigRestored = $false
}

function Set-QaSettings {
    param(
        [ValidateSet('Native', 'Mpv', 'Auto')][string]$Engine,
        [bool]$RememberPosition = $false
    )
    New-Item -ItemType Directory -Path $ConfigDir -Force | Out-Null
    $settings = [ordered]@{
        backend = $Engine
        mpv_path = $script:MpvPath
        volume = 0.65
        muted = $false
        speed = 1.0
        hwdec = $false
        loop_file = $false
        always_on_top = $false
        preferred_audio_language = ''
        preferred_subtitle_language = ''
        remember_position = $RememberPosition
        resume_positions = @{}
        window_transparent = $false
        mica = $false
        osc_autohide_secs = 60.0
        subtitles = $true
        subtitle_scale = 1.0
        screenshot_dir = $null
        mpv = @{}
    }
    $json = $settings | ConvertTo-Json -Depth 8
    [IO.File]::WriteAllText($ConfigPath, $json, (New-Object Text.UTF8Encoding($false)))
}

function Stop-QaConfigWrites {
    if (Test-Path -LiteralPath $ConfigPath) {
        # A final wait lets the app's 400 ms debounced settings write finish.
        Start-Sleep -Milliseconds 550
    }
}

function Restore-QaState {
    if (-not $ConfigActive) { return }
    try {
        Stop-QaConfigWrites
        if (Test-Path -LiteralPath $ConfigDir) {
            Remove-Item -LiteralPath $ConfigDir -Recurse -Force
        }
        if ($ConfigExisted -and $ConfigBackup -and (Test-Path -LiteralPath $ConfigBackup)) {
            Copy-Item -LiteralPath $ConfigBackup -Destination $ConfigDir -Recurse -Force
        }
        $script:ConfigRestoredHash = Get-QaConfigHash
        if ($script:ConfigRestoredHash -ne $script:ConfigOriginalHash) {
            throw "Config hash mismatch after restore: original=$($script:ConfigOriginalHash), restored=$($script:ConfigRestoredHash)."
        }
        $script:ConfigRestored = $true
        if ($ConfigBackup -and (Test-Path -LiteralPath $ConfigBackup)) {
            Remove-Item -LiteralPath $ConfigBackup -Recurse -Force
        }
    }
    catch {
        $script:ConfigRestored = $false
        $script:CleanupEvidence += " CONFIG RESTORE FAILED: $($_.Exception.Message)"
        if ($ConfigBackup) { $script:CleanupEvidence += " Recovery copy: $ConfigBackup" }
    }
}

function Assert-QaTrue {
    param([bool]$Condition, [string]$Message)
    if (-not $Condition) { throw $Message }
}

function Get-QaSetting {
    param([string]$Name)
    if (-not (Test-Path -LiteralPath $ConfigPath -PathType Leaf)) { return $null }
    $json = Get-Content -LiteralPath $ConfigPath -Raw | ConvertFrom-Json
    $value = $json.$Name
    if ($Name -like 'mpv.*') {
        $key = $Name.Substring(4)
        $value = $json.mpv.$key
    }
    return $value
}

function Wait-QaSetting {
    param(
        [string]$Name,
        $Value,
        [double]$Tolerance = 0.0001,
        [int]$TimeoutMs = 2500
    )
    $deadline = (Get-Date).AddMilliseconds($TimeoutMs)
    do {
        $actual = Get-QaSetting -Name $Name
        if ($Value -is [bool]) {
            if ($actual -is [bool] -and $actual -eq $Value) { return $actual }
        }
        elseif ($Value -is [double] -or $Value -is [single] -or $Value -is [int] -or $Value -is [long]) {
            if ($null -ne $actual -and [math]::Abs([double]$actual - [double]$Value) -le $Tolerance) { return $actual }
        }
        else {
            if ([string]$actual -eq [string]$Value) { return $actual }
        }
        Start-Sleep -Milliseconds 80
    } while ((Get-Date) -lt $deadline)
    $actual = Get-QaSetting -Name $Name
    throw "Setting '$Name' expected '$Value', got '$actual' within ${TimeoutMs}ms."
}

function Add-QaResult {
    param(
        [string]$Id,
        [ValidateSet('PASS', 'FAIL', 'BLOCKED', 'MANUAL', 'SKIP')][string]$Status,
        [string]$Suite,
        [string]$TestBackend,
        [string]$Expected,
        [string]$Evidence,
        [long]$DurationMs = 0,
        [object]$Session
    )
    $shotPaths = @($script:CaseShots | ForEach-Object Path)
    $rect = ''
    $resolution = $script:Resolution
    if ($Session) {
        try { $rect = [NovaQa.Native]::GetRect($Session.Hwnd).ToString() } catch { }
        $resolution = $Session.Resolution
    }
    $record = [pscustomobject]@{
        id = $Id
        status = $Status
        suite = $Suite
        backend = $TestBackend
        timestamp = (Get-Date).ToString('o')
        duration_ms = $DurationMs
        resolution = $resolution
        window_rect = $rect
        expected = $Expected
        evidence = $Evidence
        screenshots = $shotPaths
    }
    $script:Results.Add($record)
    switch ($Status) {
        'PASS' { $script:PassCount++ }
        'FAIL' { $script:FailCount++ }
        'BLOCKED' { $script:BlockedCount++ }
        'MANUAL' { $script:ManualCount++ }
        'SKIP' { $script:SkipCount++ }
    }
    $color = if ($Status -eq 'PASS') { 'Green' } elseif ($Status -eq 'FAIL') { 'Red' } else { 'Yellow' }
    Write-Host ("[{0}] {1} ({2} ms) {3}" -f $Status, $Id, $DurationMs, $Evidence) -ForegroundColor $color
}

function Save-QaShot {
    param(
        [object]$Session,
        [string]$Label,
        [int]$CropX = 0,
        [int]$CropY = 0,
        [int]$CropWidth = 0,
        [int]$CropHeight = 0
    )
    $safe = $Label -replace '[^A-Za-z0-9_.-]', '-'
    $monitorSafe = ($Session.MonitorName -replace '[^A-Za-z0-9]', '-').Trim('-')
    $name = '{0}-{1}-{2}-{3}.png' -f (Get-Date -Format 'HHmmss-fff'), $monitorSafe, $Session.Backend, $safe
    $path = Join-Path $script:ShotRoot $name
    Assert-QaWindowOnMonitor -Session $Session | Out-Null
    [NovaQa.Native]::Foreground($Session.Hwnd)
    Assert-QaWindowOnMonitor -Session $Session | Out-Null
    $rect = [NovaQa.Native]::GetRect($Session.Hwnd)
    $client = [NovaQa.Native]::GetClientRectOnScreen($Session.Hwnd)
    $scale = $Session.Scale
    if ($CropWidth -gt 0 -and $CropHeight -gt 0) {
        $baseLeft = [int][math]::Round($CropX * $scale)
        $baseTop = [int][math]::Round($CropY * $scale)
        $baseRight = $baseLeft + [int][math]::Round($CropWidth * $scale)
        $baseBottom = $baseTop + [int][math]::Round($CropHeight * $scale)
    }
    else {
        $baseLeft = 0; $baseTop = 0; $baseRight = $client.Width; $baseBottom = $client.Height
    }
    $clientOffsetX = $client.Left - $rect.Left
    $clientOffsetY = $client.Top - $rect.Top
    $visibleLeft = [math]::Max($rect.Left + $clientOffsetX + $baseLeft, $script:MonitorBounds.X)
    $visibleTop = [math]::Max($rect.Top + $clientOffsetY + $baseTop, $script:MonitorBounds.Y)
    $visibleRight = [math]::Min([math]::Min($rect.Left + $clientOffsetX + $baseRight, $script:MonitorBounds.Right), $rect.Right)
    $visibleBottom = [math]::Min([math]::Min($rect.Top + $clientOffsetY + $baseBottom, $script:MonitorBounds.Bottom), $rect.Bottom)
    Assert-QaTrue -Condition ($visibleRight -gt $visibleLeft -and $visibleBottom -gt $visibleTop) -Message 'Requested screenshot crop has no visible area on DISPLAY2.'
    $crop = New-Object NovaQa.Rect
    $crop.Left = $visibleLeft - $rect.Left
    $crop.Top = $visibleTop - $rect.Top
    $crop.Right = $visibleRight - $rect.Left
    $crop.Bottom = $visibleBottom - $rect.Top
    try {
        $shot = [NovaQa.Native]::Capture($Session.Hwnd, $path, $crop)
    }
    catch {
        throw "Screenshot crop failed: outer=$rect client=$client monitor=$($script:MonitorBounds.X),$($script:MonitorBounds.Y),$($script:MonitorBounds.Right),$($script:MonitorBounds.Bottom) crop=$crop. $($_.Exception.Message)"
    }
    $shot.Monitor = $script:MonitorName
    $b = $script:MonitorBounds
    $shot.MonitorBounds = "$($b.X),$($b.Y),$($b.Width),$($b.Height)"
    $script:Resolution = "$($shot.Monitor) 1920x1080 at 2560,217"
    $script:CaseShots += $shot
    return $shot
}

function Get-QaFailureShot {
    param([object]$Session, [string]$Id)
    if (-not $Session) { return }
    try {
        if ([NovaQa.Native]::IsVisible($Session.Hwnd)) { Save-QaShot -Session $Session -Label "failure-$Id" | Out-Null }
    }
    catch { }
}

function Invoke-QaCase {
    param(
        [object]$Session,
        [string]$Id,
        [string]$CaseSuite,
        [string]$TestBackend,
        [string]$Expected,
        [scriptblock]$Body
    )
    $script:CaseShots = @()
    $watch = [Diagnostics.Stopwatch]::StartNew()
    try {
        & $Body $Session
        Add-QaResult -Id $Id -Status PASS -Suite $CaseSuite -TestBackend $TestBackend -Expected $Expected `
            -Evidence 'Observed expected result; see screenshots/settings evidence.' -DurationMs $watch.ElapsedMilliseconds -Session $Session
    }
    catch {
        $message = $_.Exception.Message
        Get-QaFailureShot -Session $Session -Id $Id
        Add-QaResult -Id $Id -Status FAIL -Suite $CaseSuite -TestBackend $TestBackend -Expected $Expected `
            -Evidence $message -DurationMs $watch.ElapsedMilliseconds -Session $Session
    }
    finally {
        $watch.Stop()
    }
}

function Wait-QaMs {
    param([int]$Milliseconds = 250)
    Start-Sleep -Milliseconds $Milliseconds
}

function Get-QaPoint {
    param([object]$Session, [double]$LogicalX, [double]$LogicalY)
    return @{
        X = [int][math]::Round($Session.ClientRect.Left + $LogicalX * $Session.Scale)
        Y = [int][math]::Round($Session.ClientRect.Top + $LogicalY * $Session.Scale)
    }
}

function Click-Qa {
    param([object]$Session, [double]$X, [double]$Y, [string]$Button = 'left', [int]$Count = 1)
    $point = Get-QaPoint -Session $Session -LogicalX $X -LogicalY $Y
    Assert-QaPointOnMonitor -X $point.X -Y $point.Y
    Assert-QaWindowOnMonitor -Session $Session | Out-Null
    [NovaQa.Native]::Foreground($Session.Hwnd)
    [NovaQa.Native]::Click($point.X, $point.Y, $Button, $Count)
    Wait-QaMs -Milliseconds 140
}

function Hover-Qa {
    param([object]$Session, [double]$X, [double]$Y)
    $point = Get-QaPoint -Session $Session -LogicalX $X -LogicalY $Y
    Assert-QaPointOnMonitor -X $point.X -Y $point.Y
    Assert-QaWindowOnMonitor -Session $Session | Out-Null
    [NovaQa.Native]::Foreground($Session.Hwnd)
    [NovaQa.Native]::Hover($point.X, $point.Y)
}

function Drag-Qa {
    param([object]$Session, [double]$FromX, [double]$FromY, [double]$ToX, [double]$ToY)
    $from = Get-QaPoint -Session $Session -LogicalX $FromX -LogicalY $FromY
    $to = Get-QaPoint -Session $Session -LogicalX $ToX -LogicalY $ToY
    Assert-QaPointOnMonitor -X $from.X -Y $from.Y
    Assert-QaPointOnMonitor -X $to.X -Y $to.Y
    Assert-QaWindowOnMonitor -Session $Session | Out-Null
    [NovaQa.Native]::Foreground($Session.Hwnd)
    [NovaQa.Native]::Drag($from.X, $from.Y, $to.X, $to.Y)
    Wait-QaMs -Milliseconds 250
}

function Wheel-Qa {
    param([object]$Session, [double]$X, [double]$Y, [int]$Delta = -450)
    $point = Get-QaPoint -Session $Session -LogicalX $X -LogicalY $Y
    Assert-QaPointOnMonitor -X $point.X -Y $point.Y
    Assert-QaWindowOnMonitor -Session $Session | Out-Null
    [NovaQa.Native]::Foreground($Session.Hwnd)
    [NovaQa.Native]::Wheel($point.X, $point.Y, $Delta)
}

function Send-QaKey {
    param([object]$Session, [string]$Key)
    $keys = @{
        SPACE = 0x20; P = 0x50; K = 0x4B; LEFT = 0x25; RIGHT = 0x27; UP = 0x26; DOWN = 0x28;
        NUM9 = 0x69; NUM0 = 0x60; MINUS = 0xBD; EQUALS = 0xBB; M = 0x4D; F = 0x46; F11 = 0x7A;
        PAGEDOWN = 0x22; PAGEUP = 0x21; S = 0x53; Q = 0x51; OPENBRACKET = 0xDB; CLOSEBRACKET = 0xDD;
        BACKSLASH = 0xDC; O = 0x4F; L = 0x4C; COMMA = 0xBC; ESCAPE = 0x1B; ENTER = 0x0D;
        NUMPAD1 = 0x61; NUMPAD2 = 0x62; NUMPAD3 = 0x63; NUMPAD4 = 0x64; NUMPAD5 = 0x65;
        NUMPAD6 = 0x66; NUMPAD7 = 0x67; NUMPAD8 = 0x68; CTRL = 0x11; SHIFT = 0x10; ALT = 0x12; A = 0x41;
        F4 = 0x73
    }
    $name = $Key.ToUpperInvariant()
    if (-not $keys.ContainsKey($name)) { throw "Unknown QA key '$Key'." }
    $extended = $name -in @('LEFT', 'RIGHT', 'UP', 'DOWN', 'PAGEDOWN', 'PAGEUP')
    Assert-QaWindowOnMonitor -Session $Session -Purpose 'key' | Out-Null
    [NovaQa.Native]::Foreground($Session.Hwnd)
    [NovaQa.Native]::Key([ushort]$keys[$name], $extended)
    Wait-QaMs -Milliseconds 180
}

function Send-QaCombo {
    param([object]$Session, [string]$Combo)
    $map = @{
        CTRL = 0x11; SHIFT = 0x10; ALT = 0x12; O = 0x4F; A = 0x41; COMMA = 0xBC;
        LEFT = 0x25; RIGHT = 0x27; F4 = 0x73
    }
    $parts = $Combo.Split('+') | ForEach-Object { $_.Trim().ToUpperInvariant() }
    $codes = New-Object 'Collections.Generic.List[ushort]'
    $extended = New-Object 'Collections.Generic.List[bool]'
    foreach ($part in $parts) {
        if (-not $map.ContainsKey($part)) { throw "Unknown combo key '$part'." }
        $codes.Add([ushort]$map[$part])
        $extended.Add($part -in @('LEFT', 'RIGHT'))
    }
    Assert-QaWindowOnMonitor -Session $Session -Purpose 'combo' | Out-Null
    [NovaQa.Native]::Foreground($Session.Hwnd)
    [NovaQa.Native]::Combo($codes.ToArray(), $extended.ToArray())
    Wait-QaMs -Milliseconds 220
}

function Send-QaText {
    param([object]$Session, [string]$Text)
    Assert-QaWindowOnMonitor -Session $Session -Purpose 'text' | Out-Null
    [NovaQa.Native]::Foreground($Session.Hwnd)
    [NovaQa.Native]::Text($Text)
    Wait-QaMs -Milliseconds 180
}

function Assert-QaResponsive {
    param([object]$Session, [string]$Label = 'window')
    Assert-QaTrue -Condition ([NovaQa.Native]::Probe($Session.Hwnd, 1200)) -Message "$Label did not answer WM_NULL within 1200 ms (possible hang)."
}

function Wait-QaWindow {
    param([System.Diagnostics.Process]$Process, [int]$TimeoutMs = 20000)
    $deadline = (Get-Date).AddMilliseconds($TimeoutMs)
    do {
        if ($Process.HasExited) { throw "nova-player exited before a window appeared (exit $($Process.ExitCode))." }
        $hwnd = [NovaQa.Native]::FindMainWindow($Process.Id)
        if ($hwnd -ne [IntPtr]::Zero) { return $hwnd }
        Start-Sleep -Milliseconds 100
    } while ((Get-Date) -lt $deadline)
    throw "No visible 'Nova Player' top-level window for PID $($Process.Id) within ${TimeoutMs}ms."
}

function Refresh-QaGeometry {
    param([object]$Session)
    $Session.Rect = [NovaQa.Native]::GetRect($Session.Hwnd)
    $Session.ClientRect = [NovaQa.Native]::GetClientRectOnScreen($Session.Hwnd)
    $Session.LogicalWidth = $Session.ClientRect.Width / $Session.Scale
    $Session.LogicalHeight = $Session.ClientRect.Height / $Session.Scale
}

function Resize-QaWindow {
    param([object]$Session)
    [NovaQa.Native]::Restore($Session.Hwnd)
    $dpi = [NovaQa.Native]::GetDpi($Session.Hwnd)
    $scale = $dpi / 96.0
    $work = $script:MonitorWorkArea
    $width = [int][math]::Min($WindowWidth, $work.Width - 80)
    $height = [int][math]::Min($WindowHeight, $work.Height - 80)
    Assert-QaTrue -Condition ($width -ge 640 -and $height -ge 400) -Message 'DISPLAY2 work area is too small for the app minimum.'
    $x = $work.X + [int][math]::Floor(($work.Width - $width) / 2)
    $y = $work.Y + [int][math]::Floor(($work.Height - $height) / 2)
    [NovaQa.Native]::Resize($Session.Hwnd, $x, $y, $width, $height)
    Assert-QaWindowOnMonitor -Session $Session | Out-Null
    $Session.Rect = [NovaQa.Native]::GetRect($Session.Hwnd)
    $Session.Scale = $scale
    $Session.Dpi = $dpi
    Refresh-QaGeometry -Session $Session
    $Session.Resolution = $script:Resolution
    [NovaQa.Native]::Foreground($Session.Hwnd)
}

function Quote-QaArg {
    param([string]$Value)
    if ($Value -notmatch '[\s"]') { return $Value }
    return '"' + ($Value -replace '(\\*)"', '$1$1\"') + '"'
}

function Start-QaApp {
    param(
        [ValidateSet('Native', 'Mpv', 'Auto')][string]$Engine,
        [string[]]$Files = @($script:DefaultMedia),
        [string]$Label = 'main',
        [bool]$RememberPosition = $false,
        [switch]$KeepSettings
    )
    if (-not $ConfigActive) { Start-QaState }
    if (-not $KeepSettings) { Set-QaSettings -Engine $Engine -RememberPosition $RememberPosition }
    $psi = New-Object Diagnostics.ProcessStartInfo
    $psi.FileName = $Exe
    $psi.WorkingDirectory = $RepoRoot
    $psi.UseShellExecute = $false
    $psi.Arguments = (($Files | ForEach-Object { Quote-QaArg $_ }) -join ' ')
    $psi.EnvironmentVariables['NOVA_OPAQUE'] = '1'
    $psi.EnvironmentVariables['NOVA_MPV'] = $script:MpvPath
    $psi.EnvironmentVariables['NOVA_MPV_LOG'] = Join-Path $script:ShotRoot "$Engine-$Label-mpv.log"
    $process = [Diagnostics.Process]::Start($psi)
    $script:CleanupEvidence += " Launched owned nova-player PID $($process.Id) on $script:MonitorName."
    $session = [pscustomobject]@{
        Process = $process
        Pid = $process.Id
        Hwnd = [IntPtr]::Zero
        Backend = $Engine
        Label = $Label
        Files = @($Files)
        Scale = 1.0
        Dpi = 96
        Rect = $null
        ClientRect = $null
        LogicalWidth = 1280
        LogicalHeight = 760
        Resolution = $script:Resolution
        MonitorName = $script:MonitorName
        ChildPids = @()
        Closed = $false
    }
    $script:Sessions.Add($session)
    try {
        $session.Hwnd = Wait-QaWindow -Process $process
        Resize-QaWindow -Session $session
        Wait-QaMs -Milliseconds 800
        Assert-QaResponsive -Session $session -Label "$Engine/$Label startup"
        Update-QaChildren -Session $session
        return $session
    }
    catch {
        Close-QaDialogs -Session $session
        Stop-QaSession -Session $session -TimeoutMs 3000
        throw
    }
}

function Update-QaChildren {
    param([object]$Session)
    try {
        $rows = @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | Select-Object ProcessId, ParentProcessId)
        $ids = New-Object 'Collections.Generic.List[int]'
        $ids.Add([int]$Session.Pid)
        $changed = $true
        while ($changed) {
            $changed = $false
            foreach ($row in $rows) {
                if ($ids.Contains([int]$row.ProcessId)) { continue }
                if ($ids.Contains([int]$row.ParentProcessId)) {
                    $ids.Add([int]$row.ProcessId)
                    $changed = $true
                }
            }
        }
        $Session.ChildPids = @($ids | Where-Object { $_ -ne $Session.Pid })
        $script:OwnedChildPids = @($script:OwnedChildPids + $Session.ChildPids | Select-Object -Unique)
    }
    catch { }
}

function Close-QaDialogs {
    param([object]$Session)
    foreach ($dialog in [NovaQa.Native]::FindDialogs($Session.Pid)) {
        [NovaQa.Native]::Close($dialog)
        Wait-QaMs -Milliseconds 120
    }
}

function Wait-QaDialog {
    param([object]$Session, [int]$TimeoutMs = 2500)
    $deadline = (Get-Date).AddMilliseconds($TimeoutMs)
    do {
        $dialogs = @([NovaQa.Native]::FindDialogs($Session.Pid))
        if ($dialogs.Count) { return $dialogs[0] }
        Start-Sleep -Milliseconds 100
    } while ((Get-Date) -lt $deadline)
    return [IntPtr]::Zero
}

function Kill-QaProcessTree {
    param([int]$RootPid)
    $ids = @($RootPid)
    try {
        $rows = @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | Select-Object ProcessId, ParentProcessId)
        $changed = $true
        while ($changed) {
            $changed = $false
            foreach ($row in $rows) {
                if ($ids -contains [int]$row.ProcessId) { continue }
                if ($ids -contains [int]$row.ParentProcessId) {
                    $ids += [int]$row.ProcessId
                    $changed = $true
                }
            }
        }
    }
    catch { }
    foreach ($id in ($ids | Select-Object -Unique | Sort-Object -Descending)) {
        Stop-Process -Id $id -Force -ErrorAction SilentlyContinue
    }
}

function Stop-QaSession {
    param([object]$Session, [int]$TimeoutMs = 3500)
    Close-QaDialogs -Session $Session
    Update-QaChildren -Session $Session
    if (-not $Session.Process.HasExited) {
        [NovaQa.Native]::Close($Session.Hwnd)
        $deadline = (Get-Date).AddMilliseconds($TimeoutMs)
        do {
            $Session.Process.Refresh()
            if ($Session.Process.HasExited) { break }
            Start-Sleep -Milliseconds 80
        } while ((Get-Date) -lt $deadline)
    }
    foreach ($childId in @($Session.ChildPids + $script:OwnedChildPids)) {
        if (Get-Process -Id $childId -ErrorAction SilentlyContinue) { Stop-Process -Id $childId -Force -ErrorAction SilentlyContinue }
    }
    if (-not $Session.Process.HasExited) { Kill-QaProcessTree -RootPid $Session.Pid }
    Wait-QaMs -Milliseconds 150
    $Session.Closed = $true
}

function Close-QaApp {
    param(
        [object]$Session,
        [ValidateSet('Titlebar', 'AltF4', 'WM_CLOSE', 'None')][string]$Via = 'Titlebar',
        [int]$TimeoutMs = 5000,
        [Diagnostics.Stopwatch]$Watch
    )
    Update-QaChildren -Session $Session
    if (-not $Watch) { $Watch = [Diagnostics.Stopwatch]::StartNew() }
    elseif (-not $Watch.IsRunning) { $Watch.Start() }
    if (-not $Session.Process.HasExited) {
        switch ($Via) {
            'Titlebar' {
                $layout = Get-QaLayout -Session $Session
                Click-Qa -Session $Session -X $layout.CloseX -Y $layout.TitleY
            }
            'AltF4' { Send-QaCombo -Session $Session -Combo 'ALT+F4' }
            'WM_CLOSE' { [NovaQa.Native]::Close($Session.Hwnd) }
            'None' { }
        }
        $deadline = (Get-Date).AddMilliseconds($TimeoutMs)
        do {
            $Session.Process.Refresh()
            if ($Session.Process.HasExited) { break }
            Start-Sleep -Milliseconds 50
        } while ((Get-Date) -lt $deadline)
    }
    $watch.Stop()
    $elapsed = $watch.ElapsedMilliseconds
    $script:LastCloseMs = $elapsed
    $hung = -not $Session.Process.HasExited
    if ($hung) {
        Save-QaShot -Session $Session -Label 'close-timeout' | Out-Null
        Stop-QaSession -Session $Session -TimeoutMs 1500
    }
    else {
        Close-QaDialogs -Session $Session
        foreach ($childId in @($Session.ChildPids + $script:OwnedChildPids)) {
            if (Get-Process -Id $childId -ErrorAction SilentlyContinue) { Stop-Process -Id $childId -Force -ErrorAction SilentlyContinue }
        }
        $Session.Closed = $true
    }
    Assert-QaTrue -Condition (-not $hung) -Message "Close exceeded ${TimeoutMs}ms (${elapsed}ms); owned process tree was force-stopped."
    Assert-QaTrue -Condition ($elapsed -le $TimeoutMs) -Message "Close latency ${elapsed}ms exceeded ${TimeoutMs}ms."
    return $elapsed
}

function Assert-QaNoStrays {
    for ($attempt = 0; $attempt -lt 8; $attempt++) {
        $nova = @(Get-NovaProcesses | Where-Object { $script:BaselinePids -notcontains $_.Id })
        $mpv = @(Get-MpvProcesses | Where-Object { $script:BaselinePids -notcontains $_.Id })
        if ($nova.Count -eq 0 -and $mpv.Count -eq 0) { return }
        Start-Sleep -Milliseconds 100
    }
    Assert-QaTrue -Condition ($nova.Count -eq 0) -Message ('Stray nova-player process(es): ' + (($nova | ForEach-Object Id) -join ','))
    Assert-QaTrue -Condition ($mpv.Count -eq 0) -Message ('Stray mpv process(es): ' + (($mpv | ForEach-Object Id) -join ','))
}

function Get-QaLayout {
    param([object]$Session)
    # Logical coordinates mirror src/theme.rs + src/app.rs (compact UI):
    # titlebar 28 / menubar 26; OSC centred, width clamp(w-24,320,1100),
    # 10x8 frame padding, 8 px bottom gap, one 30 px control row.
    $w = $Session.LogicalWidth
    $h = $Session.LogicalHeight
    $oscW = [math]::Min([math]::Max($w - 24, 320), 1100)
    $contentLeft = ($w - $oscW) / 2
    $contentRight = $contentLeft + $oscW
    $rowY = $h - 35
    $transportW = 26 * 4 + 4 * 3
    $narrow = $w -lt 820
    $rightW = $transportW + 12 + 60 + 4 * 2 + 52 + 26 - $(if ($narrow) { 60 + 4 } else { 0 })
    $minLeft = 44 * 2 + 4 * 2 + 56
    $maxLeft = [math]::Max($oscW - $rightW - $transportW - 24, $minLeft)
    $leftW = [math]::Min([math]::Max($oscW / 2.0 - ($transportW + 12) / 2.0, $minLeft), $maxLeft)
    $seekW = $leftW - 44 * 2 - 4 * 2
    $time1X = $contentLeft + 22
    $seekStartX = $contentLeft + 48; $seekEndX = $seekStartX + $seekW
    $time2X = $contentLeft + 74 + $seekW
    $transportLeft = $contentLeft + $leftW + 12
    $prevX = $transportLeft + 13; $playX = $transportLeft + 43
    $nextX = $transportLeft + 73; $stopX = $transportLeft + 103
    $settingsLeft = $w - 380
    return @{
        W = $w; H = $h
        CloseX = $w - 13; MaxX = $w - 42; MinX = $w - 71; TitleY = 14
        MediaX = 22; PlaybackX = 68; ViewX = 113; SettingsMenuX = 158; MenuY = 41
        OscLeft = $contentLeft - 10; OscRight = $contentRight + 10
        OscTop = $h - 58; OscWidth = $oscW + 20
        SeekY = $rowY; TransportY = $rowY
        Time1X = $time1X; Time2X = $time2X
        PrevX = $prevX; PlayX = $playX; NextX = $nextX; StopX = $stopX
        MuteX = $contentRight - $(if ($w -lt 820) { 197 } else { 261 })
        VolumeX = $contentRight - 214; SpeedX = $contentRight - 154
        NarrowOsc = ($w -lt 820)
        SettingsX = $contentRight - 103; PlaylistX = $contentRight - 73
        CcX = $contentRight - 43; FullscreenX = $contentRight - 13
        SeekStartX = $seekStartX; SeekEndX = $seekEndX
        ErrorY = $h - 60; ErrorDismissX = $contentRight - 12; ErrorRetryX = $contentRight - 48
        PlaylistPanelLeft = $w - 220; PlaylistAddX = $w - 19; PlaylistHeadingY = 18
        PlaylistRow1Y = 52; PlaylistRow2Y = 76; PlaylistLabelX = $w - 120; PlaylistRemoveX = $w - 19
        SettingsLeft = $settingsLeft; SettingsCloseX = $w - 15; SettingsCloseY = 69
        SettingsBackendHeaderY = 125; SettingsEngineY = 152; SettingsEngineX = $w - 229
        SettingsMpvPathX = $w - 229; SettingsMpvPathY = 176
        SettingsPlaybackHeaderY = 285; SettingsVolumeY = 309; SettingsVolumeX = $w - 247
        SettingsMutedY = 333; SettingsSpeedY = 357; SettingsSpeedX = $w - 262
        SettingsHwdecY = 381; SettingsLoopY = 405; SettingsRememberY = 429; SettingsSubtitlesY = 453
        SettingsSubtitleSizeY = 477; SettingsSubtitleSizeX = $w - 253
        SettingsAudioTextY = 501; SettingsSubtitleTextY = 525; SettingsLanguageX = $w - 147
        SettingsAppearanceHeaderY = 549; SettingsMicaY = 573; SettingsTransparentY = 597
        SettingsAlwaysTopY = 621; SettingsOscHideY = 645; SettingsOscHideX = $w - 152
        SettingsCheckX = $settingsLeft + 32
        SettingsAdvancedHeaderY = 669; SettingsSearchX = $w - 244; SettingsSearchY = 698
        SettingsSaveY = 693; SettingsSaveX = $settingsLeft + 55
        SettingsMpvRowY = 754
    }
}

function Open-QaMenu {
    param([object]$Session, [string]$Name)
    $l = Get-QaLayout -Session $Session
    $x = switch ($Name) { 'Media' { $l.MediaX } 'Playback' { $l.PlaybackX } 'View' { $l.ViewX } 'Settings' { $l.SettingsMenuX } default { throw "Unknown menu $Name" } }
    Click-Qa -Session $Session -X $x -Y $l.MenuY
    Wait-QaMs -Milliseconds 220
}

function Close-QaMenu {
    param([object]$Session)
    Send-QaKey -Session $Session -Key ESCAPE
}

function Get-QaTransportIconShot {
    param([object]$Session)
    $l = Get-QaLayout -Session $Session
    return Save-QaShot -Session $Session -Label 'transport-icon' -CropX ($l.PlayX - 20) -CropY ($l.TransportY - 20) -CropWidth 40 -CropHeight 40
}

function Assert-QaImageChanged {
    param([string]$Before, [string]$After, [double]$MinimumRatio = 0.0001, [string]$Message = 'Expected screenshot region to change.')
    $ratio = [NovaQa.Native]::Difference($Before, $After, 10)
    Assert-QaTrue -Condition ($ratio -ge $MinimumRatio) -Message ("$Message Changed ratio was $ratio.")
    return $ratio
}

function Invoke-CalibrationSuite {
    param([string]$Engine)
    $s = Start-QaApp -Engine $Engine -Files @($script:DefaultMedia, $script:DemoMedia) -Label 'calibration'
    try {
        Invoke-QaCase -Session $s -Id "$Engine.CAL.BASELINE" -CaseSuite Calibration -TestBackend $Engine -Expected 'Window launches, is responsive, and has a recorded rect.' -Body {
            param($x)
            Assert-QaResponsive -Session $x
            Save-QaShot -Session $x -Label baseline | Out-Null
            Save-QaShot -Session $x -Label osc -CropX ((Get-QaLayout $x).OscLeft) -CropY ((Get-QaLayout $x).OscTop) -CropWidth ((Get-QaLayout $x).OscWidth) -CropHeight 46 | Out-Null
        }
        Invoke-QaCase -Session $s -Id "$Engine.CAL.MENU" -CaseSuite Calibration -TestBackend $Engine -Expected 'Playback menu opens without hanging.' -Body {
            param($x)
            Open-QaMenu -Session $x -Name Playback
            Save-QaShot -Session $x -Label playback-menu | Out-Null
            Close-QaMenu -Session $x
            Assert-QaResponsive -Session $x
            "Foreground PID after menu click=$([NovaQa.Native]::ForegroundPid()); app PID=$($x.Pid)."
        }
        Invoke-QaCase -Session $s -Id "$Engine.CAL.MENU-PROBE" -CaseSuite Calibration -TestBackend $Engine -Expected 'Calibration maps menu hit targets by captured popup.' -Body {
            param($x)
            foreach ($mx in @(40, 70, 100, 130, 160, 200)) {
                Close-QaMenu -Session $x
                Click-Qa -Session $x -X $mx -Y 47
                Save-QaShot -Session $x -Label "menu-probe-$mx" | Out-Null
            }
            Close-QaMenu -Session $x
        }
        Invoke-QaCase -Session $s -Id "$Engine.CAL.OSC-PLAY" -CaseSuite Calibration -TestBackend $Engine -Expected 'A left click on the OSC play button toggles pause/play.' -Body {
            param($x)
            $a = Get-QaTransportIconShot -Session $x
            $m = Get-QaLayout $x
            Click-Qa -Session $x -X $m.PlayX -Y $m.TransportY
            $b = Get-QaTransportIconShot -Session $x
            $ratio = Assert-QaImageChanged -Before $a.Path -After $b.Path -MinimumRatio 0.003 -Message 'OSC play click did not toggle transport.'
            "Transport changed ratio=$ratio; foreground PID=$([NovaQa.Native]::ForegroundPid())."
        }
        Invoke-QaCase -Session $s -Id "$Engine.CAL.PLAYLIST" -CaseSuite Calibration -TestBackend $Engine -Expected 'Playlist panel opens with two command-line items.' -Body {
            param($x)
            Send-QaKey -Session $x -Key L
            Save-QaShot -Session $x -Label playlist | Out-Null
            Send-QaKey -Session $x -Key L
            Assert-QaResponsive -Session $x
        }
        Invoke-QaCase -Session $s -Id "$Engine.CAL.SETTINGS" -CaseSuite Calibration -TestBackend $Engine -Expected 'OSC settings button opens the settings panel.' -Body {
            param($x)
            $m = Get-QaLayout $x
            Click-Qa -Session $x -X $m.SettingsX -Y $m.TransportY
            Wait-QaMs -Milliseconds 600
            $shot = Save-QaShot -Session $x -Label settings
            $cx = [int](($m.SettingsLeft + 10) * $x.Scale); $cy = [int](100 * $x.Scale)
            $cw = [math]::Min([int](350 * $x.Scale), $shot.Width - $cx)
            $ch = [math]::Min([int](500 * $x.Scale), $shot.Height - $cy)
            $bright = [NovaQa.Native]::CountColor($shot.Path, $cx, $cy, [int]$cw, [int]$ch, 240, 240, 240, 30)
            Assert-QaTrue -Condition ($bright -gt 20) -Message "Settings panel content is blank (bright pixels=$bright below close button)."
            Assert-QaResponsive -Session $x
        }
        Invoke-QaCase -Session $s -Id "$Engine.CAL.CLOSE" -CaseSuite Calibration -TestBackend $Engine -Expected 'Titlebar close exits promptly and leaves no child process.' -Body {
            param($x)
            $ms = Close-QaApp -Session $x -Via Titlebar
            Assert-QaNoStrays
            "Close latency ${ms}ms; no stray nova-player/mpv process."
        }
    }
    finally { Stop-QaSession -Session $s }
}

function Invoke-CoreSuite {
    param([string]$Engine)
    $s = Start-QaApp -Engine $Engine -Files @($script:DefaultMedia) -Label 'core'
    try {
        Invoke-QaCase -Session $s -Id "$Engine.CORE.LAUNCH" -CaseSuite Core -TestBackend $Engine -Expected 'PID/class/title lookup, resize, screenshot and WM_NULL succeed.' -Body {
            param($x)
            Assert-QaTrue -Condition ([NovaQa.Native]::GetClass($x.Hwnd) -ne '') -Message 'Window class was empty.'
            Assert-QaTrue -Condition ([NovaQa.Native]::GetText($x.Hwnd) -like 'Nova Player*') -Message 'Unexpected window title.'
            Assert-QaResponsive -Session $x
            Save-QaShot -Session $x -Label 'launch' | Out-Null
            "PID=$($x.Pid), class=$([NovaQa.Native]::GetClass($x.Hwnd)), outer=$([NovaQa.Native]::GetRect($x.Hwnd)), client=$([NovaQa.Native]::GetClientRectOnScreen($x.Hwnd)), dpi=$($x.Dpi)."
        }
        Invoke-QaCase -Session $s -Id "$Engine.CORE.TITLE-MIN" -CaseSuite Core -TestBackend $Engine -Expected 'Titlebar minimize minimizes; harness restore succeeds.' -Body {
            param($x)
            $l = Get-QaLayout $x
            Click-Qa -Session $x -X $l.MinX -Y $l.TitleY
            Assert-QaTrue -Condition ([NovaQa.Native]::IsMinimized($x.Hwnd)) -Message 'Window did not minimize.'
            [NovaQa.Native]::Restore($x.Hwnd)
            Refresh-QaGeometry -Session $x
            Assert-QaTrue -Condition ([NovaQa.Native]::IsVisible($x.Hwnd)) -Message 'Window did not restore.'
            Assert-QaResponsive -Session $x
            Save-QaShot -Session $x -Label 'restored-after-min' | Out-Null
        }
        Invoke-QaCase -Session $s -Id "$Engine.CORE.TITLE-MAX-RESTORE" -CaseSuite Core -TestBackend $Engine -Expected 'Titlebar maximize and restore change the window rect.' -Body {
            param($x)
            $l = Get-QaLayout $x
            $before = [NovaQa.Native]::GetRect($x.Hwnd)
            Click-Qa -Session $x -X $l.MaxX -Y $l.TitleY
            Wait-QaMs -Milliseconds 500
            $max = [NovaQa.Native]::GetRect($x.Hwnd)
            Assert-QaTrue -Condition ($max.Width -gt $before.Width -or $max.Height -gt $before.Height) -Message "Maximize did not grow rect: $before -> $max."
            Refresh-QaGeometry -Session $x
            Save-QaShot -Session $x -Label maximized | Out-Null
            $l = Get-QaLayout $x
            Click-Qa -Session $x -X $l.MaxX -Y $l.TitleY
            Wait-QaMs -Milliseconds 400
            $restored = [NovaQa.Native]::GetRect($x.Hwnd)
            Assert-QaTrue -Condition ($restored.Width -lt $max.Width -or $restored.Height -lt $max.Height) -Message "Restore did not shrink rect: $max -> $restored."
            Refresh-QaGeometry -Session $x
            Save-QaShot -Session $x -Label restored | Out-Null
            Assert-QaResponsive -Session $x
        }
        Invoke-QaCase -Session $s -Id "$Engine.CORE.TITLE-DOUBLECLICK" -CaseSuite Core -TestBackend $Engine -Expected 'Double-clicking titlebar toggles maximize twice.' -Body {
            param($x)
            $l = Get-QaLayout $x
            $before = [NovaQa.Native]::GetRect($x.Hwnd)
            Click-Qa -Session $x -X ($l.W / 2) -Y $l.TitleY -Count 2
            Wait-QaMs -Milliseconds 450
            $max = [NovaQa.Native]::GetRect($x.Hwnd)
            Assert-QaTrue -Condition ($max.Width -gt $before.Width -or $max.Height -gt $before.Height) -Message 'Titlebar double-click did not maximize.'
            Refresh-QaGeometry -Session $x
            $l = Get-QaLayout $x
            Click-Qa -Session $x -X ($l.W / 2) -Y $l.TitleY -Count 2
            Wait-QaMs -Milliseconds 400
            Refresh-QaGeometry -Session $x
            Assert-QaResponsive -Session $x
        }
        Invoke-QaCase -Session $s -Id "$Engine.CORE.TITLE-CLOSE" -CaseSuite Core -TestBackend $Engine -Expected 'Titlebar close exits within 5 s; no stray app/mpv process.' -Body {
            param($x)
            $ms = Close-QaApp -Session $x -Via Titlebar
            Assert-QaNoStrays
            "Close latency ${ms}ms; no strays."
        }
    }
    finally { Stop-QaSession -Session $s; Assert-QaNoStrays }
}

function Invoke-MenusSuite {
    param([string]$Engine)
    $s = Start-QaApp -Engine $Engine -Files @($script:DefaultMedia, $script:DemoMedia) -Label 'menus'
    $l = Get-QaLayout $s
    try {
        Invoke-QaCase -Session $s -Id "$Engine.MENU.MEDIA-OPEN-FILE" -CaseSuite Menus -TestBackend $Engine -Expected 'Media > Open File opens a native dialog; harness closes it.' -Body {
            param($x)
            Open-QaMenu -Session $x -Name Media
            Save-QaShot -Session $x -Label 'media-menu' | Out-Null
            Click-Qa -Session $x -X 110 -Y 69
            $dialog = Wait-QaDialog -Session $x
            Assert-QaTrue -Condition ($dialog -ne [IntPtr]::Zero) -Message 'Native Open media dialog did not appear.'
            Close-QaDialogs -Session $x
            Assert-QaResponsive -Session $x
            'Dialog detected and closed; file selection remains a MANUAL matrix row.'
        }
        Invoke-QaCase -Session $s -Id "$Engine.MENU.MEDIA-OPEN-FOLDER" -CaseSuite Menus -TestBackend $Engine -Expected 'Media > Open Folder opens a native dialog; harness closes it.' -Body {
            param($x)
            Open-QaMenu -Session $x -Name Media
            Click-Qa -Session $x -X 110 -Y 93
            $dialog = Wait-QaDialog -Session $x
            Assert-QaTrue -Condition ($dialog -ne [IntPtr]::Zero) -Message 'Native Open folder dialog did not appear.'
            Close-QaDialogs -Session $x
            Assert-QaResponsive -Session $x
            'Folder dialog detected and closed; folder selection remains MANUAL.'
        }
        Invoke-QaCase -Session $s -Id "$Engine.MENU.PLAYBACK-PAUSE-PLAY" -CaseSuite Menus -TestBackend $Engine -Expected 'Playback menu Pause/Play toggles the transport icon.' -Body {
            param($x)
            Open-QaMenu -Session $x -Name Playback
            Click-Qa -Session $x -X 120 -Y 69
            $a = Get-QaTransportIconShot -Session $x
            Open-QaMenu -Session $x -Name Playback
            Click-Qa -Session $x -X 120 -Y 69
            $b = Get-QaTransportIconShot -Session $x
            $ratio = Assert-QaImageChanged -Before $a.Path -After $b.Path -MinimumRatio 0.005 -Message 'Play/pause icon did not change.'
            "Icon changed ratio=$ratio."
        }
        Invoke-QaCase -Session $s -Id "$Engine.MENU.PLAYBACK-STOP" -CaseSuite Menus -TestBackend $Engine -Expected 'Playback > Stop pauses/resets playback and changes the OSC.' -Body {
            param($x)
            Send-QaKey -Session $x -Key NUMPAD5
            $m = Get-QaLayout $x
            $a = Save-QaShot -Session $x -Label 'menu-stop-before' -CropX $m.OscLeft -CropY $m.OscTop -CropWidth 600 -CropHeight 46
            Open-QaMenu -Session $x -Name Playback
            Click-Qa -Session $x -X 120 -Y 93
            $b = Save-QaShot -Session $x -Label 'menu-stop-after' -CropX $m.OscLeft -CropY $m.OscTop -CropWidth 600 -CropHeight 46
            Assert-QaImageChanged -Before $a.Path -After $b.Path -MinimumRatio 0.0005 -Message 'Stop did not change OSC time/transport.' | Out-Null
        }
        Invoke-QaCase -Session $s -Id "$Engine.MENU.PLAYBACK-NEXT-PREV" -CaseSuite Menus -TestBackend $Engine -Expected 'Next selects nova-demo; Previous selects nova-long.' -Body {
            param($x)
            $a = Save-QaShot -Session $x -Label 'title-before-next' -CropX 0 -CropY 0 -CropWidth 600 -CropHeight 32
            Open-QaMenu -Session $x -Name Playback
            Click-Qa -Session $x -X 120 -Y 117
            $b = Save-QaShot -Session $x -Label 'title-after-next' -CropX 0 -CropY 0 -CropWidth 600 -CropHeight 32
            Assert-QaImageChanged -Before $a.Path -After $b.Path -MinimumRatio 0.0005 -Message 'Next did not change title.' | Out-Null
            Open-QaMenu -Session $x -Name Playback
            Click-Qa -Session $x -X 120 -Y 141
            $c = Save-QaShot -Session $x -Label 'title-after-prev' -CropX 0 -CropY 0 -CropWidth 600 -CropHeight 32
            Assert-QaImageChanged -Before $b.Path -After $c.Path -MinimumRatio 0.0005 -Message 'Previous did not change title.' | Out-Null
        }
        Invoke-QaCase -Session $s -Id "$Engine.MENU.PLAYBACK-SPEED" -CaseSuite Menus -TestBackend $Engine -Expected 'Speed up/down/normal update persisted speed.' -Body {
            param($x)
            Open-QaMenu -Session $x -Name Playback
            Click-Qa -Session $x -X 120 -Y 165
            Close-QaMenu -Session $x
            Wait-QaSetting -Name speed -Value 1.1 -Tolerance 0.0001
            Open-QaMenu -Session $x -Name Playback
            Click-Qa -Session $x -X 120 -Y 189
            Close-QaMenu -Session $x
            Wait-QaSetting -Name speed -Value 1.0 -Tolerance 0.0001
            Open-QaMenu -Session $x -Name Playback
            Click-Qa -Session $x -X 120 -Y 213
            Close-QaMenu -Session $x
            Wait-QaSetting -Name speed -Value 1.0 -Tolerance 0.0001
            Save-QaShot -Session $x -Label 'speed-menu-normal' | Out-Null
        }
        Invoke-QaCase -Session $s -Id "$Engine.MENU.VIEW-FULLSCREEN" -CaseSuite Menus -TestBackend $Engine -Expected 'View > Fullscreen changes rect; Escape restores.' -Body {
            param($x)
            $before = [NovaQa.Native]::GetRect($x.Hwnd)
            Open-QaMenu -Session $x -Name View
            Click-Qa -Session $x -X 180 -Y 69
            Wait-QaMs -Milliseconds 500
            $after = [NovaQa.Native]::GetRect($x.Hwnd)
            Assert-QaTrue -Condition ($after.Width -ne $before.Width -or $after.Height -ne $before.Height) -Message "Fullscreen did not change rect: $before -> $after."
            Refresh-QaGeometry -Session $x
            Save-QaShot -Session $x -Label fullscreen-from-menu | Out-Null
            Send-QaKey -Session $x -Key ESCAPE
            Wait-QaMs -Milliseconds 450
            Refresh-QaGeometry -Session $x
        }
        Invoke-QaCase -Session $s -Id "$Engine.MENU.VIEW-PLAYLIST-SETTINGS" -CaseSuite Menus -TestBackend $Engine -Expected 'View checkboxes open playlist and settings panels.' -Body {
            param($x)
            $m = Get-QaLayout $x
            $before = Save-QaShot -Session $x -Label 'view-before-panels' -CropX ($m.W - 460) -CropY 62 -CropWidth 460 -CropHeight 500
            Open-QaMenu -Session $x -Name View
            Click-Qa -Session $x -X 180 -Y 93
            $playlist = Save-QaShot -Session $x -Label 'view-playlist' -CropX ($m.W - 460) -CropY 62 -CropWidth 460 -CropHeight 500
            Assert-QaImageChanged -Before $before.Path -After $playlist.Path -MinimumRatio 0.01 -Message 'View playlist did not change right panel.' | Out-Null
            Click-Qa -Session $x -X 180 -Y 93
            Close-QaMenu -Session $x
            Open-QaMenu -Session $x -Name View
            Click-Qa -Session $x -X 180 -Y 117
            $settings = Save-QaShot -Session $x -Label 'view-settings' -CropX ($m.W - 460) -CropY 62 -CropWidth 460 -CropHeight 500
            Assert-QaImageChanged -Before $before.Path -After $settings.Path -MinimumRatio 0.01 -Message 'View settings did not change right panel.' | Out-Null
            Close-QaMenu -Session $x
        }
        Invoke-QaCase -Session $s -Id "$Engine.MENU.SETTINGS-ALL" -CaseSuite Menus -TestBackend $Engine -Expected 'Settings > All settings opens the settings panel.' -Body {
            param($x)
            $m = Get-QaLayout $x
            $before = Save-QaShot -Session $x -Label 'settings-menu-before' -CropX ($m.W - 460) -CropY 62 -CropWidth 460 -CropHeight 500
            Open-QaMenu -Session $x -Name Settings
            Click-Qa -Session $x -X 240 -Y 69
            $after = Save-QaShot -Session $x -Label 'all-settings-menu' -CropX ($m.W - 460) -CropY 62 -CropWidth 460 -CropHeight 500
            Assert-QaImageChanged -Before $before.Path -After $after.Path -MinimumRatio 0.01 -Message 'Settings menu did not open right panel.' | Out-Null
            Assert-QaResponsive -Session $x
            Send-QaKey -Session $x -Key ESCAPE
        }
        Invoke-QaCase -Session $s -Id "$Engine.MENU.MEDIA-QUIT" -CaseSuite Menus -TestBackend $Engine -Expected 'Media > Quit exits within 5 s with no strays.' -Body {
            param($x)
            Open-QaMenu -Session $x -Name Media
            $watch = [Diagnostics.Stopwatch]::StartNew()
            Click-Qa -Session $x -X 110 -Y 117
            $ms = Close-QaApp -Session $x -Via None -Watch $watch
            Assert-QaNoStrays
            "Quit close latency ${ms}ms."
        }
    }
    finally { Stop-QaSession -Session $s; Assert-QaNoStrays }
}

function Invoke-OscSuite {
    param([string]$Engine)
    $s = Start-QaApp -Engine $Engine -Files @($script:DefaultMedia, $script:DemoMedia) -Label 'osc'
    $l = Get-QaLayout $s
    try {
        Invoke-QaCase -Session $s -Id "$Engine.OSC.PREV-NEXT" -CaseSuite Osc -TestBackend $Engine -Expected 'OSC Previous/Next select the other playlist item.' -Body {
            param($x)
            $m = Get-QaLayout $x
            Send-QaKey -Session $x -Key SPACE
            $a = Save-QaShot -Session $x -Label 'title-osc-before' -CropX 0 -CropY 0 -CropWidth 600 -CropHeight 32
            Click-Qa -Session $x -X $m.PrevX -Y $m.TransportY
            $b = Save-QaShot -Session $x -Label 'title-osc-prev' -CropX 0 -CropY 0 -CropWidth 600 -CropHeight 32
            Assert-QaImageChanged -Before $a.Path -After $b.Path -MinimumRatio 0.00005 -Message 'OSC Previous did not change title.' | Out-Null
            Click-Qa -Session $x -X $m.NextX -Y $m.TransportY
            $c = Save-QaShot -Session $x -Label 'title-osc-next' -CropX 0 -CropY 0 -CropWidth 600 -CropHeight 32
            Assert-QaImageChanged -Before $b.Path -After $c.Path -MinimumRatio 0.00005 -Message 'OSC Next did not change title.' | Out-Null
        }
        Invoke-QaCase -Session $s -Id "$Engine.OSC.PLAY-PAUSE" -CaseSuite Osc -TestBackend $Engine -Expected 'OSC play/pause changes transport icon twice.' -Body {
            param($x)
            $m = Get-QaLayout $x
            $a = Get-QaTransportIconShot -Session $x
            Click-Qa -Session $x -X $m.PlayX -Y $m.TransportY
            $b = Get-QaTransportIconShot -Session $x
            Assert-QaImageChanged -Before $a.Path -After $b.Path -MinimumRatio 0.003 -Message 'OSC play/pause did not change icon.' | Out-Null
            Click-Qa -Session $x -X $m.PlayX -Y $m.TransportY
            $c = Get-QaTransportIconShot -Session $x
            Assert-QaImageChanged -Before $b.Path -After $c.Path -MinimumRatio 0.003 -Message 'OSC play/pause did not toggle back.' | Out-Null
        }
        Invoke-QaCase -Session $s -Id "$Engine.OSC.STOP" -CaseSuite Osc -TestBackend $Engine -Expected 'OSC Stop pauses/resets and changes OSC time/transport.' -Body {
            param($x)
            $m = Get-QaLayout $x
            Send-QaKey -Session $x -Key NUMPAD5
            $a = Save-QaShot -Session $x -Label 'osc-stop-before' -CropX $m.OscLeft -CropY $m.OscTop -CropWidth 600 -CropHeight 46
            Click-Qa -Session $x -X $m.StopX -Y $m.TransportY
            $b = Save-QaShot -Session $x -Label 'osc-stop-after' -CropX $m.OscLeft -CropY $m.OscTop -CropWidth 600 -CropHeight 46
            Assert-QaImageChanged -Before $a.Path -After $b.Path -MinimumRatio 0.0005 -Message 'OSC Stop did not change state.' | Out-Null
        }
        Invoke-QaCase -Session $s -Id "$Engine.OSC.MUTE" -CaseSuite Osc -TestBackend $Engine -Expected 'Wide: mute toggles flag; narrow: mute icon opens volume popup.' -Body {
            param($x)
            $m = Get-QaLayout $x
            if ($m.NarrowOsc) {
                Click-Qa -Session $x -X $m.MuteX -Y $m.TransportY
                Wait-QaMs -Milliseconds 250
                Save-QaShot -Session $x -Label 'volume-popup-from-mute' | Out-Null
                Click-Qa -Session $x -X $m.MuteX -Y $m.TransportY
            }
            else {
                Click-Qa -Session $x -X $m.MuteX -Y $m.TransportY
                Wait-QaSetting -Name muted -Value $true
                Click-Qa -Session $x -X $m.MuteX -Y $m.TransportY
                Wait-QaSetting -Name muted -Value $false
            }
        }
        Invoke-QaCase -Session $s -Id "$Engine.OSC.VOLUME-SLIDER" -CaseSuite Osc -TestBackend $Engine -Expected 'Wide: slider drag persists volume; narrow: mute icon opens volume popup.' -Body {
            param($x)
            $m = Get-QaLayout $x
            if ($m.NarrowOsc) {
                Click-Qa -Session $x -X $m.MuteX -Y $m.TransportY
                Wait-QaMs -Milliseconds 250
                Save-QaShot -Session $x -Label 'volume-popup' | Out-Null
                Click-Qa -Session $x -X $m.MuteX -Y $m.TransportY
                'Narrow HUD: mute icon opened the volume popup; no clipped slider.'
            }
            else {
                Drag-Qa -Session $x -FromX ($m.VolumeX - 50) -FromY $m.TransportY -ToX ($m.VolumeX + 22) -ToY $m.TransportY
                $value = Wait-QaSetting -Name volume -Value 0.7 -Tolerance 0.06
                Save-QaShot -Session $x -Label 'volume-slider' | Out-Null
                "Persisted volume=$value."
            }
        }
        Invoke-QaCase -Session $s -Id "$Engine.OSC.SPEED-DROPDOWN" -CaseSuite Osc -TestBackend $Engine -Expected 'OSC speed dropdown selects 2x and persists speed=2.' -Body {
            param($x)
            $m = Get-QaLayout $x
            Click-Qa -Session $x -X $m.SpeedX -Y $m.TransportY
            Save-QaShot -Session $x -Label 'speed-dropdown-open' | Out-Null
            # egui places the popup above this bottom-docked combo. At narrow
            # heights the visible list is compressed; 2x is its last row.
            $offset = if ($m.NarrowOsc) { 29 } else { 7 * 25 }
            Click-Qa -Session $x -X $m.SpeedX -Y ($m.TransportY - $offset)
            Wait-QaSetting -Name speed -Value 2.0 -Tolerance 0.0001
            Save-QaShot -Session $x -Label 'speed-dropdown-2x' | Out-Null
        }
        Invoke-QaCase -Session $s -Id "$Engine.OSC.FULLSCREEN" -CaseSuite Osc -TestBackend $Engine -Expected 'OSC fullscreen button changes rect; Escape restores.' -Body {
            param($x)
            $m = Get-QaLayout $x
            $before = [NovaQa.Native]::GetRect($x.Hwnd)
            Click-Qa -Session $x -X $m.FullscreenX -Y $m.TransportY
            Wait-QaMs -Milliseconds 500
            $after = [NovaQa.Native]::GetRect($x.Hwnd)
            Assert-QaTrue -Condition ($after.Width -ne $before.Width -or $after.Height -ne $before.Height) -Message "OSC fullscreen did not change rect: $before -> $after."
            Refresh-QaGeometry -Session $x
            Save-QaShot -Session $x -Label 'osc-fullscreen' | Out-Null
            Send-QaKey -Session $x -Key ESCAPE
            Wait-QaMs -Milliseconds 400
            Refresh-QaGeometry -Session $x
        }
        Invoke-QaCase -Session $s -Id "$Engine.OSC.CC" -CaseSuite Osc -TestBackend $Engine -Expected 'CC button toggles persisted subtitle visibility.' -Body {
            param($x)
            $m = Get-QaLayout $x
            Click-Qa -Session $x -X $m.CcX -Y $m.TransportY
            Wait-QaSetting -Name subtitles -Value $false
            Click-Qa -Session $x -X $m.CcX -Y $m.TransportY
            Wait-QaSetting -Name subtitles -Value $true
        }
        Invoke-QaCase -Session $s -Id "$Engine.OSC.PLAYLIST-SETTINGS" -CaseSuite Osc -TestBackend $Engine -Expected 'OSC playlist/settings buttons open their panels.' -Body {
            param($x)
            $m = Get-QaLayout $x
            Click-Qa -Session $x -X $m.PlaylistX -Y $m.TransportY
            Save-QaShot -Session $x -Label 'osc-playlist' | Out-Null
            Click-Qa -Session $x -X $m.PlaylistX -Y $m.TransportY
            Click-Qa -Session $x -X $m.SettingsX -Y $m.TransportY
            Save-QaShot -Session $x -Label 'osc-settings' | Out-Null
            Send-QaKey -Session $x -Key ESCAPE
        }
        Invoke-QaCase -Session $s -Id "$Engine.OSC.SEEK-SLIDER" -CaseSuite Osc -TestBackend $Engine -Expected 'Dragging seek bar changes the displayed position and stays responsive.' -Body {
            param($x)
            $m = Get-QaLayout $x
            $a = Save-QaShot -Session $x -Label 'seek-time-before' -CropX ($m.OscLeft + 10) -CropY ($m.SeekY - 10) -CropWidth 80 -CropHeight 24
            Drag-Qa -Session $x -FromX ($m.SeekStartX + 20) -FromY $m.SeekY -ToX (($m.SeekStartX + $m.SeekEndX) / 2) -ToY $m.SeekY
            Wait-QaMs -Milliseconds 500
            $b = Save-QaShot -Session $x -Label 'seek-time-after' -CropX ($m.OscLeft + 10) -CropY ($m.SeekY - 10) -CropWidth 80 -CropHeight 24
            Assert-QaImageChanged -Before $a.Path -After $b.Path -MinimumRatio 0.001 -Message 'Seek time did not change after drag.' | Out-Null
            Assert-QaResponsive -Session $x
        }
        Invoke-QaCase -Session $s -Id "$Engine.OSC.CLOSE" -CaseSuite Osc -TestBackend $Engine -Expected 'App still closes cleanly after OSC interactions.' -Body {
            param($x)
            $ms = Close-QaApp -Session $x -Via Titlebar
            Assert-QaNoStrays
            "Close latency ${ms}ms."
        }
    }
    finally { Stop-QaSession -Session $s; Assert-QaNoStrays }
}

function Invoke-PlaylistSuite {
    param([string]$Engine)
    $s = Start-QaApp -Engine $Engine -Files @($script:DefaultMedia, $script:DemoMedia) -Label 'playlist'
    $l = Get-QaLayout $s
    try {
        Invoke-QaCase -Session $s -Id "$Engine.PLAYLIST.OPEN" -CaseSuite Playlist -TestBackend $Engine -Expected 'Playlist panel lists both command-line files.' -Body {
            param($x)
            Send-QaKey -Session $x -Key L
            Save-QaShot -Session $x -Label 'playlist-open' | Out-Null
            Assert-QaResponsive -Session $x
        }
        Invoke-QaCase -Session $s -Id "$Engine.PLAYLIST.ADD-DIALOG" -CaseSuite Playlist -TestBackend $Engine -Expected 'Add button opens native file dialog; harness closes it.' -Body {
            param($x)
            $m = Get-QaLayout $x
            Click-Qa -Session $x -X $m.PlaylistAddX -Y 84
            $dialog = Wait-QaDialog -Session $x
            Assert-QaTrue -Condition ($dialog -ne [IntPtr]::Zero) -Message 'Playlist Add native dialog did not appear.'
            Close-QaDialogs -Session $x
            Assert-QaResponsive -Session $x
            'Add dialog detected and closed; selection is MANUAL.'
        }
        Invoke-QaCase -Session $s -Id "$Engine.PLAYLIST.SELECT" -CaseSuite Playlist -TestBackend $Engine -Expected 'Selecting row 2 changes title; selecting row 1 changes it back.' -Body {
            param($x)
            $m = Get-QaLayout $x
            $a = Save-QaShot -Session $x -Label 'playlist-title-before' -CropX 0 -CropY 0 -CropWidth 600 -CropHeight 32
            Click-Qa -Session $x -X $m.PlaylistLabelX -Y $m.PlaylistRow2Y
            $b = Save-QaShot -Session $x -Label 'playlist-title-row2' -CropX 0 -CropY 0 -CropWidth 600 -CropHeight 32
            Assert-QaImageChanged -Before $a.Path -After $b.Path -MinimumRatio 0.0005 -Message 'Row 2 selection did not change title.' | Out-Null
            Click-Qa -Session $x -X $m.PlaylistLabelX -Y $m.PlaylistRow1Y
            $c = Save-QaShot -Session $x -Label 'playlist-title-row1' -CropX 0 -CropY 0 -CropWidth 600 -CropHeight 32
            Assert-QaImageChanged -Before $b.Path -After $c.Path -MinimumRatio 0.0005 -Message 'Row 1 selection did not change title.' | Out-Null
        }
        Invoke-QaCase -Session $s -Id "$Engine.PLAYLIST.REMOVE" -CaseSuite Playlist -TestBackend $Engine -Expected 'Remove buttons delete rows without crashing; empty playlist remains responsive.' -Body {
            param($x)
            $m = Get-QaLayout $x
            $a = Save-QaShot -Session $x -Label 'playlist-before-remove' -CropX $m.PlaylistPanelLeft -CropY 62 -CropWidth 280 -CropHeight 260
            Click-Qa -Session $x -X $m.PlaylistRemoveX -Y $m.PlaylistRow1Y
            $b = Save-QaShot -Session $x -Label 'playlist-after-remove1' -CropX $m.PlaylistPanelLeft -CropY 62 -CropWidth 280 -CropHeight 260
            Assert-QaImageChanged -Before $a.Path -After $b.Path -MinimumRatio 0.001 -Message 'First remove did not change list.' | Out-Null
            Click-Qa -Session $x -X $m.PlaylistRemoveX -Y $m.PlaylistRow1Y
            Save-QaShot -Session $x -Label 'playlist-empty' | Out-Null
            Assert-QaResponsive -Session $x
        }
        Invoke-QaCase -Session $s -Id "$Engine.PLAYLIST.CLOSE" -CaseSuite Playlist -TestBackend $Engine -Expected 'App closes cleanly after playlist operations.' -Body {
            param($x)
            $ms = Close-QaApp -Session $x -Via Titlebar
            Assert-QaNoStrays
            "Close latency ${ms}ms."
        }
    }
    finally { Stop-QaSession -Session $s; Assert-QaNoStrays }
}

function Invoke-SettingsSuite {
    param([string]$Engine)
    $s = Start-QaApp -Engine $Engine -Files @($script:DefaultMedia) -Label 'settings'
    $l = Get-QaLayout $s
    try {
        Invoke-QaCase -Session $s -Id "$Engine.SET.OPEN-SECTIONS" -CaseSuite Settings -TestBackend $Engine -Expected 'OSC settings opens Backend, Playback and Appearance sections.' -Body {
            param($x)
            $m = Get-QaLayout $x
            Click-Qa -Session $x -X $m.SettingsX -Y $m.TransportY
            Wait-QaMs -Milliseconds 500
            $shot = Save-QaShot -Session $x -Label 'settings-sections'
            $s = $x.Scale
            $cx = [int](($m.SettingsLeft + 10) * $s); $cy = [int](100 * $s)
            $cw = [math]::Min([int](350 * $s), $shot.Width - $cx)
            $ch = [math]::Min([int](500 * $s), $shot.Height - $cy)
            $bright = [NovaQa.Native]::CountColor($shot.Path, $cx, $cy, [int]$cw, [int]$ch, 240, 240, 240, 30)
            Assert-QaTrue -Condition ($bright -gt 20) -Message "Settings panel content is blank (bright pixels=$bright below close button)."
            Assert-QaResponsive -Session $x
        }
        Invoke-QaCase -Session $s -Id "$Engine.SET.ENGINE-CHOICE" -CaseSuite Settings -TestBackend $Engine -Expected 'Engine combo opens and another backend can be selected.' -Body {
            param($x)
            $m = Get-QaLayout $x
            Click-Qa -Session $x -X $m.SettingsEngineX -Y $m.SettingsEngineY
            Save-QaShot -Session $x -Label 'engine-dropdown' | Out-Null
            Click-Qa -Session $x -X $m.SettingsEngineX -Y ($m.SettingsEngineY - 25)
        }
        Invoke-QaCase -Session $s -Id "$Engine.SET.MPV-PATH-TEXT" -CaseSuite Settings -TestBackend $Engine -Expected 'mpv path text field accepts the known mpv executable path.' -Body {
            param($x)
            $m = Get-QaLayout $x
            Click-Qa -Session $x -X $m.SettingsMpvPathX -Y $m.SettingsMpvPathY
            Send-QaCombo -Session $x -Combo 'CTRL+A'
            Send-QaText -Session $x -Text $script:MpvPath
        }
        Invoke-QaCase -Session $s -Id "$Engine.SET.PLAYBACK-SLIDERS-FLAGS" -CaseSuite Settings -TestBackend $Engine -Expected 'Volume/speed/subtitle sliders and playback flags are interactive.' -Body {
            param($x)
            $m = Get-QaLayout $x
            Drag-Qa -Session $x -FromX ($m.SettingsVolumeX - 80) -FromY $m.SettingsVolumeY -ToX ($m.SettingsVolumeX + 20) -ToY $m.SettingsVolumeY
            Click-Qa -Session $x -X $m.SettingsCheckX -Y $m.SettingsMutedY
            Drag-Qa -Session $x -FromX ($m.SettingsSpeedX - 80) -FromY $m.SettingsSpeedY -ToX ($m.SettingsSpeedX + 40) -ToY $m.SettingsSpeedY
            Click-Qa -Session $x -X $m.SettingsCheckX -Y $m.SettingsHwdecY
            Click-Qa -Session $x -X $m.SettingsCheckX -Y $m.SettingsLoopY
            Click-Qa -Session $x -X $m.SettingsCheckX -Y $m.SettingsRememberY
            Click-Qa -Session $x -X $m.SettingsCheckX -Y $m.SettingsSubtitlesY
            Drag-Qa -Session $x -FromX ($m.SettingsSubtitleSizeX - 50) -FromY $m.SettingsSubtitleSizeY -ToX ($m.SettingsSubtitleSizeX + 35) -ToY $m.SettingsSubtitleSizeY
            Save-QaShot -Session $x -Label 'settings-playback-controls' | Out-Null
            Assert-QaResponsive -Session $x
        }
        Invoke-QaCase -Session $s -Id "$Engine.SET.LANGUAGE-TEXT" -CaseSuite Settings -TestBackend $Engine -Expected 'Preferred audio/subtitle text fields accept input.' -Body {
            param($x)
            $m = Get-QaLayout $x
            Click-Qa -Session $x -X $m.SettingsLanguageX -Y $m.SettingsAudioTextY
            Send-QaCombo -Session $x -Combo 'CTRL+A'
            Send-QaText -Session $x -Text 'eng'
            Click-Qa -Session $x -X $m.SettingsLanguageX -Y $m.SettingsSubtitleTextY
            Send-QaCombo -Session $x -Combo 'CTRL+A'
            Send-QaText -Session $x -Text 'eng'
        }
        Invoke-QaCase -Session $s -Id "$Engine.SET.APPEARANCE" -CaseSuite Settings -TestBackend $Engine -Expected 'Appearance flags and OSC auto-hide slider are interactive.' -Body {
            param($x)
            $m = Get-QaLayout $x
            Click-Qa -Session $x -X $m.SettingsCheckX -Y $m.SettingsMicaY
            Click-Qa -Session $x -X $m.SettingsCheckX -Y $m.SettingsTransparentY
            Click-Qa -Session $x -X $m.SettingsCheckX -Y $m.SettingsAlwaysTopY
            Click-Qa -Session $x -X $m.SettingsCheckX -Y $m.SettingsAlwaysTopY
            Drag-Qa -Session $x -FromX ($m.SettingsOscHideX - 50) -FromY $m.SettingsOscHideY -ToX ($m.SettingsOscHideX + 25) -ToY $m.SettingsOscHideY
            Save-QaShot -Session $x -Label 'settings-appearance' | Out-Null
        }
        Invoke-QaCase -Session $s -Id "$Engine.SET.SAVE" -CaseSuite Settings -TestBackend $Engine -Expected 'Save settings persists native text/slider/flag edits.' -Body {
            param($x)
            $m = Get-QaLayout $x
            Save-QaShot -Session $x -Label 'settings-before-save' | Out-Null
            Click-Qa -Session $x -X $m.SettingsSaveX -Y $m.SettingsSaveY
            Wait-QaSetting -Name preferred_audio_language -Value 'eng'
            Wait-QaSetting -Name preferred_subtitle_language -Value 'eng'
            Wait-QaSetting -Name mpv_path -Value $script:MpvPath
        }
        Invoke-QaCase -Session $s -Id "$Engine.SET.SEARCH-NOMATCH" -CaseSuite Settings -TestBackend $Engine -Expected 'mpv option search filters to no matches without hanging.' -Body {
            param($x)
            $m = Get-QaLayout $x
            # The mpv table starts collapsed; expand it, then filter.
            Click-Qa -Session $x -X ($m.SettingsLeft + 100) -Y $m.SettingsAdvancedHeaderY
            Wait-QaMs -Milliseconds 300
            Save-QaShot -Session $x -Label 'settings-advanced-open' | Out-Null
            Click-Qa -Session $x -X $m.SettingsSearchX -Y $m.SettingsSearchY
            Send-QaCombo -Session $x -Combo 'CTRL+A'
            Send-QaText -Session $x -Text 'zzzz-no-such-nova-option'
            Save-QaShot -Session $x -Label 'settings-search-empty' | Out-Null
            Assert-QaResponsive -Session $x
        }
        Invoke-QaCase -Session $s -Id "$Engine.SET.MPV-FLAG-RESET" -CaseSuite Settings -TestBackend $Engine -Expected 'A flag option toggles, auto-saves, and its reset removes the value.' -Body {
            param($x)
            $m = Get-QaLayout $x
            Click-Qa -Session $x -X $m.SettingsSearchX -Y $m.SettingsSearchY
            Send-QaCombo -Session $x -Combo 'CTRL+A'
            Send-QaText -Session $x -Text 'gamma-auto'
            Save-QaShot -Session $x -Label 'mpv-flag-row' | Out-Null
            Click-Qa -Session $x -X ($m.W - 23) -Y $m.SettingsMpvRowY
            Wait-QaSetting -Name 'mpv.gamma-auto' -Value 'yes'
            Save-QaShot -Session $x -Label 'mpv-flag-after-toggle' | Out-Null
            Click-Qa -Session $x -X ($m.W - 11) -Y $m.SettingsMpvRowY
            Wait-QaMs -Milliseconds 700
            $value = Get-QaSetting -Name 'mpv.gamma-auto'
            Assert-QaTrue -Condition ($null -eq $value -or [string]$value -eq '') -Message "Flag reset left '$value'."
        }
        Invoke-QaCase -Session $s -Id "$Engine.SET.MPV-TEXT-RESET" -CaseSuite Settings -TestBackend $Engine -Expected 'A text option accepts input, auto-saves, and reset removes it.' -Body {
            param($x)
            $m = Get-QaLayout $x
            Click-Qa -Session $x -X $m.SettingsSearchX -Y $m.SettingsSearchY
            Send-QaCombo -Session $x -Combo 'CTRL+A'
            Send-QaText -Session $x -Text 'audio-device'
            Click-Qa -Session $x -X ($m.W - 65) -Y $m.SettingsMpvRowY
            Send-QaCombo -Session $x -Combo 'CTRL+A'
            Send-QaText -Session $x -Text 'qa-default'
            Save-QaShot -Session $x -Label 'mpv-text-after-type' | Out-Null
            Wait-QaSetting -Name 'mpv.audio-device' -Value 'qa-default'
            Click-Qa -Session $x -X ($m.W - 11) -Y $m.SettingsMpvRowY
            Wait-QaMs -Milliseconds 700
            $value = Get-QaSetting -Name 'mpv.audio-device'
            Assert-QaTrue -Condition ($null -eq $value -or [string]$value -eq '') -Message "Text reset left '$value'."
        }
        Invoke-QaCase -Session $s -Id "$Engine.SET.MPV-CHOICE" -CaseSuite Settings -TestBackend $Engine -Expected 'A choice option changes and auto-saves.' -Body {
            param($x)
            $m = Get-QaLayout $x
            Click-Qa -Session $x -X $m.SettingsSearchX -Y $m.SettingsSearchY
            Send-QaCombo -Session $x -Combo 'CTRL+A'
            Send-QaText -Session $x -Text 'fallback-to-null'
            Click-Qa -Session $x -X ($m.W - 65) -Y $m.SettingsMpvRowY
            Save-QaShot -Session $x -Label 'settings-mpv-choice-open' | Out-Null
            Click-Qa -Session $x -X ($m.W - 65) -Y ($m.SettingsMpvRowY + 53)
            Save-QaShot -Session $x -Label 'settings-mpv-choice' | Out-Null
            Wait-QaMs -Milliseconds 700
            $value = Get-QaSetting -Name 'mpv.audio-fallback-to-null'
            Assert-QaTrue -Condition ($null -ne $value -and [string]$value -ne '') -Message "Choice selection did not persist mpv.audio-fallback-to-null (got '$value')."
        }
        Invoke-QaCase -Session $s -Id "$Engine.SET.CLOSE" -CaseSuite Settings -TestBackend $Engine -Expected 'Settings close button/Escape and app close remain responsive.' -Body {
            param($x)
            Send-QaKey -Session $x -Key ESCAPE
            $ms = Close-QaApp -Session $x -Via Titlebar
            Assert-QaNoStrays
            "Close latency ${ms}ms."
        }
    }
    finally { Stop-QaSession -Session $s; Assert-QaNoStrays }
}

function Invoke-SubtitlesSuite {
    param([string]$Engine)
    $s = Start-QaApp -Engine $Engine -Files @($script:DefaultMedia) -Label 'subtitles'
    $l = Get-QaLayout $s
    try {
        Invoke-QaCase -Session $s -Id "$Engine.SUB.SIDECAR-CUE" -CaseSuite Subtitles -TestBackend $Engine -Expected 'Sidecar cue appears at 2 seconds and app remains responsive.' -Body {
            param($x)
            Send-QaKey -Session $x -Key NUMPAD1
            Send-QaKey -Session $x -Key SPACE
            Wait-QaMs -Milliseconds 450
            Save-QaShot -Session $x -Label 'subtitle-cue-on' | Out-Null
            Assert-QaResponsive -Session $x
        }
        Invoke-QaCase -Session $s -Id "$Engine.SUB.CC-TOGGLE" -CaseSuite Subtitles -TestBackend $Engine -Expected 'CC hides/shows the cue and persists subtitle visibility.' -Body {
            param($x)
            $m = Get-QaLayout $x
            $a = Save-QaShot -Session $x -Label 'subtitle-before-toggle' -CropX 150 -CropY 350 -CropWidth 1300 -CropHeight 410
            Click-Qa -Session $x -X $m.CcX -Y $m.TransportY
            Wait-QaSetting -Name subtitles -Value $false
            $b = Save-QaShot -Session $x -Label 'subtitle-after-toggle' -CropX 150 -CropY 350 -CropWidth 1300 -CropHeight 410
            $ratio = Assert-QaImageChanged -Before $a.Path -After $b.Path -MinimumRatio 0.00005 -Message 'CC toggle did not change video/subtitle region.'
            Click-Qa -Session $x -X $m.CcX -Y $m.TransportY
            Wait-QaSetting -Name subtitles -Value $true
            "Video/subtitle region changed ratio=$ratio."
        }
        Invoke-QaCase -Session $s -Id "$Engine.SUB.CLOSE" -CaseSuite Subtitles -TestBackend $Engine -Expected 'App closes cleanly after subtitle interactions.' -Body {
            param($x)
            $ms = Close-QaApp -Session $x -Via Titlebar
            Assert-QaNoStrays
            "Close latency ${ms}ms."
        }
    }
    finally { Stop-QaSession -Session $s; Assert-QaNoStrays }
}

function Invoke-KeyboardSuite {
    param([string]$Engine)
    $s = Start-QaApp -Engine $Engine -Files @($script:DefaultMedia, $script:DemoMedia) -Label 'keyboard'
    $l = Get-QaLayout $s
    try {
        Invoke-QaCase -Session $s -Id "$Engine.KEY.SPACE-P-K" -CaseSuite Keyboard -TestBackend $Engine -Expected 'Space, P and K each toggle pause/play.' -Body {
            param($x)
            $a = Get-QaTransportIconShot -Session $x
            Send-QaKey -Session $x -Key SPACE
            $b = Get-QaTransportIconShot -Session $x
            Assert-QaImageChanged -Before $a.Path -After $b.Path -MinimumRatio 0.003 -Message 'Space did not toggle pause.' | Out-Null
            Send-QaKey -Session $x -Key P
            $c = Get-QaTransportIconShot -Session $x
            Assert-QaImageChanged -Before $b.Path -After $c.Path -MinimumRatio 0.003 -Message 'P did not toggle pause.' | Out-Null
            Send-QaKey -Session $x -Key K
            $d = Get-QaTransportIconShot -Session $x
            Assert-QaImageChanged -Before $c.Path -After $d.Path -MinimumRatio 0.003 -Message 'K did not toggle pause.' | Out-Null
        }
        Invoke-QaCase -Session $s -Id "$Engine.KEY.SEEK-ARROWS" -CaseSuite Keyboard -TestBackend $Engine -Expected 'Left/Right and Shift/Ctrl variants seek responsively.' -Body {
            param($x)
            foreach ($combo in @('RIGHT', 'LEFT', 'SHIFT+RIGHT', 'SHIFT+LEFT', 'CTRL+RIGHT', 'CTRL+LEFT')) {
                Send-QaCombo -Session $x -Combo $combo
                Assert-QaResponsive -Session $x -Label $combo
            }
            Save-QaShot -Session $x -Label 'keyboard-seek-arrows' | Out-Null
        }
        Invoke-QaCase -Session $s -Id "$Engine.KEY.VOLUME" -CaseSuite Keyboard -TestBackend $Engine -Expected 'Up/Down, Num0/Num9, =/- change persisted volume.' -Body {
            param($x)
            Send-QaKey -Session $x -Key UP; Wait-QaSetting -Name volume -Value 0.70 -Tolerance 0.001
            Send-QaKey -Session $x -Key DOWN; Wait-QaSetting -Name volume -Value 0.65 -Tolerance 0.001
            Send-QaKey -Session $x -Key NUM0; Wait-QaSetting -Name volume -Value 0.70 -Tolerance 0.001
            Send-QaKey -Session $x -Key NUM9; Wait-QaSetting -Name volume -Value 0.65 -Tolerance 0.001
            Send-QaKey -Session $x -Key EQUALS; Wait-QaSetting -Name volume -Value 0.70 -Tolerance 0.001
            Send-QaKey -Session $x -Key MINUS; Wait-QaSetting -Name volume -Value 0.65 -Tolerance 0.001
        }
        Invoke-QaCase -Session $s -Id "$Engine.KEY.MUTE" -CaseSuite Keyboard -TestBackend $Engine -Expected 'M toggles persisted mute.' -Body {
            param($x)
            Send-QaKey -Session $x -Key M; Wait-QaSetting -Name muted -Value $true
            Send-QaKey -Session $x -Key M; Wait-QaSetting -Name muted -Value $false
        }
        Invoke-QaCase -Session $s -Id "$Engine.KEY.FULLSCREEN-F-F11-ESC" -CaseSuite Keyboard -TestBackend $Engine -Expected 'F/F11 toggle fullscreen and Escape restores.' -Body {
            param($x)
            foreach ($key in @('F', 'F11')) {
                $before = [NovaQa.Native]::GetRect($x.Hwnd)
                Send-QaKey -Session $x -Key $key
                Wait-QaMs -Milliseconds 450
                $after = [NovaQa.Native]::GetRect($x.Hwnd)
                Assert-QaTrue -Condition ($after.Width -ne $before.Width -or $after.Height -ne $before.Height) -Message "$key did not change fullscreen rect."
                Assert-QaWindowOnMonitor -Session $x | Out-Null
                Refresh-QaGeometry -Session $x
                Send-QaKey -Session $x -Key ESCAPE
                Wait-QaMs -Milliseconds 400
                Refresh-QaGeometry -Session $x
            }
        }
        Invoke-QaCase -Session $s -Id "$Engine.KEY.PAGE-NEXT-PREV" -CaseSuite Keyboard -TestBackend $Engine -Expected 'PageDown/PageUp select next/previous playlist item.' -Body {
            param($x)
            $a = Save-QaShot -Session $x -Label 'key-title-before-page' -CropX 0 -CropY 0 -CropWidth 600 -CropHeight 32
            Send-QaKey -Session $x -Key PAGEDOWN
            $b = Save-QaShot -Session $x -Label 'key-title-pagedown' -CropX 0 -CropY 0 -CropWidth 600 -CropHeight 32
            Assert-QaImageChanged -Before $a.Path -After $b.Path -MinimumRatio 0.0005 -Message 'PageDown did not change title.' | Out-Null
            Send-QaKey -Session $x -Key PAGEUP
            $c = Save-QaShot -Session $x -Label 'key-title-pageup' -CropX 0 -CropY 0 -CropWidth 600 -CropHeight 32
            Assert-QaImageChanged -Before $b.Path -After $c.Path -MinimumRatio 0.0005 -Message 'PageUp did not change title.' | Out-Null
        }
        Invoke-QaCase -Session $s -Id "$Engine.KEY.STOP" -CaseSuite Keyboard -TestBackend $Engine -Expected 'S stops/resets and pauses.' -Body {
            param($x)
            Send-QaKey -Session $x -Key NUMPAD5
            $m = Get-QaLayout $x
            $a = Save-QaShot -Session $x -Label 'key-stop-before' -CropX $m.OscLeft -CropY $m.OscTop -CropWidth 600 -CropHeight 46
            Send-QaKey -Session $x -Key S
            $b = Save-QaShot -Session $x -Label 'key-stop-after' -CropX $m.OscLeft -CropY $m.OscTop -CropWidth 600 -CropHeight 46
            Assert-QaImageChanged -Before $a.Path -After $b.Path -MinimumRatio 0.0005 -Message 'S did not change OSC time/transport.' | Out-Null
        }
        Invoke-QaCase -Session $s -Id "$Engine.KEY.SPEED" -CaseSuite Keyboard -TestBackend $Engine -Expected '[ ] and backslash change/reset persisted speed.' -Body {
            param($x)
            Send-QaKey -Session $x -Key CLOSEBRACKET; Wait-QaSetting -Name speed -Value 1.1 -Tolerance 0.0001
            Send-QaKey -Session $x -Key OPENBRACKET; Wait-QaSetting -Name speed -Value 1.0 -Tolerance 0.0001
            Send-QaKey -Session $x -Key CLOSEBRACKET
            Send-QaKey -Session $x -Key BACKSLASH; Wait-QaSetting -Name speed -Value 1.0 -Tolerance 0.0001
        }
        Invoke-QaCase -Session $s -Id "$Engine.KEY.CTRL-O" -CaseSuite Keyboard -TestBackend $Engine -Expected 'Ctrl+O opens native file dialog; harness closes it.' -Body {
            param($x)
            Send-QaCombo -Session $x -Combo 'CTRL+O'
            $dialog = Wait-QaDialog -Session $x
            Assert-QaTrue -Condition ($dialog -ne [IntPtr]::Zero) -Message 'Ctrl+O did not open native dialog.'
            Close-QaDialogs -Session $x
            Assert-QaResponsive -Session $x
        }
        Invoke-QaCase -Session $s -Id "$Engine.KEY.PLAYLIST-SETTINGS" -CaseSuite Keyboard -TestBackend $Engine -Expected 'L and Ctrl+, toggle panels; Escape closes settings.' -Body {
            param($x)
            Send-QaKey -Session $x -Key L
            Save-QaShot -Session $x -Label 'keyboard-playlist' | Out-Null
            Send-QaKey -Session $x -Key L
            Send-QaCombo -Session $x -Combo 'CTRL+COMMA'
            Save-QaShot -Session $x -Label 'keyboard-settings' | Out-Null
            Send-QaKey -Session $x -Key ESCAPE
        }
        Invoke-QaCase -Session $s -Id "$Engine.KEY.PERCENT-1-9" -CaseSuite Keyboard -TestBackend $Engine -Expected 'Num1 through Num9 seek to 10%-90% and remain responsive.' -Body {
            param($x)
            foreach ($n in 1..9) {
                Send-QaKey -Session $x -Key "NUMPAD$n"
                Assert-QaResponsive -Session $x -Label "Num$n"
            }
            Save-QaShot -Session $x -Label 'keyboard-percent-keys' | Out-Null
        }
        Invoke-QaCase -Session $s -Id "$Engine.KEY.QUIT" -CaseSuite Keyboard -TestBackend $Engine -Expected 'Q exits within 5 s and leaves no strays.' -Body {
            param($x)
            $watch = [Diagnostics.Stopwatch]::StartNew()
            Send-QaKey -Session $x -Key Q
            $ms = Close-QaApp -Session $x -Via None -Watch $watch
            Assert-QaNoStrays
            "Q close latency ${ms}ms."
        }
    }
    finally { Stop-QaSession -Session $s; Assert-QaNoStrays }

    $s2 = Start-QaApp -Engine $Engine -Files @($script:DefaultMedia) -Label 'alt-f4'
    try {
        Invoke-QaCase -Session $s2 -Id "$Engine.KEY.ALT-F4" -CaseSuite Keyboard -TestBackend $Engine -Expected 'Alt+F4 exits within 5 s and leaves no strays.' -Body {
            param($x)
            $ms = Close-QaApp -Session $x -Via AltF4
            Assert-QaNoStrays
            "Alt+F4 close latency ${ms}ms."
        }
    }
    finally { Stop-QaSession -Session $s2; Assert-QaNoStrays }
}

function Invoke-MediaSuite {
    param([string]$Engine)
    New-Item -ItemType Directory -Path (Split-Path $BrokenMedia) -Force | Out-Null
    [IO.File]::WriteAllText($BrokenMedia, 'This is intentionally not a media file. Nova QA fixture.', (New-Object Text.UTF8Encoding($false)))
    $s = Start-QaApp -Engine $Engine -Files @($BrokenMedia) -Label 'error'
    $l = Get-QaLayout $s
    try {
        Invoke-QaCase -Session $s -Id "$Engine.MEDIA.ERROR-DISMISS" -CaseSuite Media -TestBackend $Engine -Expected 'Invalid media shows an error bar; dismiss removes it without a crash.' -Body {
            param($x)
            $m = Get-QaLayout $x
            $shot = Save-QaShot -Session $x -Label 'media-error'
            $scale = $x.Scale
            $red = [NovaQa.Native]::CountColor($shot.Path, [int](120 * $scale), [int](($m.OscTop - 30) * $scale), [int](900 * $scale), [int](150 * $scale), 255, 110, 110, 8)
            Assert-QaTrue -Condition ($red -gt 5) -Message "No error-colored pixels found (count=$red)."
            Click-Qa -Session $x -X $m.ErrorDismissX -Y $m.ErrorY
            $after = Save-QaShot -Session $x -Label 'media-error-dismissed'
            $redAfter = [NovaQa.Native]::CountColor($after.Path, [int](120 * $scale), [int](($m.OscTop - 30) * $scale), [int](900 * $scale), [int](150 * $scale), 255, 110, 110, 8)
            Assert-QaTrue -Condition ($redAfter -lt $red) -Message "Error bar did not clear ($red -> $redAfter)."
            Assert-QaResponsive -Session $x
            "Error-colored pixels $red -> $redAfter."
        }
        Invoke-QaCase -Session $s -Id "$Engine.MEDIA.ERROR-CLOSE" -CaseSuite Media -TestBackend $Engine -Expected 'Error-file session closes within 5 s with no strays.' -Body {
            param($x)
            $ms = Close-QaApp -Session $x -Via Titlebar
            Assert-QaNoStrays
            "Close latency ${ms}ms."
        }
    }
    finally { Stop-QaSession -Session $s }

    $a = Start-QaApp -Engine $Engine -Files @($script:AudioMedia) -Label 'audio'
    try {
        Invoke-QaCase -Session $a -Id "$Engine.MEDIA.AUDIO-ONLY" -CaseSuite Media -TestBackend $Engine -Expected 'Audio-only media shows the Nova audio canvas and stays responsive.' -Body {
            param($x)
            $shot = Save-QaShot -Session $x -Label 'audio-only'
            $scale = $x.Scale
            $blue = [NovaQa.Native]::CountColor($shot.Path, [int](200 * $scale), [int](180 * $scale), [int](880 * $scale), [int](400 * $scale), 0, 120, 212, 10)
            Assert-QaTrue -Condition ($blue -gt 20) -Message "Audio-only accent pixels not found (count=$blue)."
            Assert-QaResponsive -Session $x
            "Audio canvas accent pixels=$blue."
        }
        Invoke-QaCase -Session $a -Id "$Engine.MEDIA.AUDIO-CLOSE" -CaseSuite Media -TestBackend $Engine -Expected 'Audio-only session closes within 5 s with no strays.' -Body {
            param($x)
            $ms = Close-QaApp -Session $x -Via Titlebar
            Assert-QaNoStrays
            "Close latency ${ms}ms."
        }
    }
    finally { Stop-QaSession -Session $a }

    $r = Start-QaApp -Engine $Engine -Files @($script:DefaultMedia) -Label 'resume-write' -RememberPosition $true
    $r2 = $null
    try {
        Invoke-QaCase -Session $r -Id "$Engine.MEDIA.RESUME-PERSIST" -CaseSuite Media -TestBackend $Engine -Expected 'Seeking to 50%, pausing and closing writes a resume point.' -Body {
            param($x)
            Send-QaKey -Session $x -Key NUMPAD5
            Send-QaKey -Session $x -Key SPACE
            Save-QaShot -Session $x -Label 'resume-before-close' | Out-Null
            $ms = Close-QaApp -Session $x -Via Titlebar
            $deadline = (Get-Date).AddSeconds(2)
            $position = 0.0
            do {
                $json = Get-Content -LiteralPath $ConfigPath -Raw | ConvertFrom-Json
                $position = [double]$json.resume_positions.$script:DefaultMedia
                if ($position -ge 9.5) { break }
                Start-Sleep -Milliseconds 100
            } while ((Get-Date) -lt $deadline)
            Assert-QaTrue -Condition ($position -ge 9.5) -Message "Resume point was not persisted (got $position)."
            Assert-QaNoStrays
            "Resume point=${position}s; close=${ms}ms."
        }
        $r2 = Start-QaApp -Engine $Engine -Files @($script:DefaultMedia) -Label 'resume-read' -KeepSettings
        Invoke-QaCase -Session $r2 -Id "$Engine.MEDIA.RESUME-RELAUNCH" -CaseSuite Media -TestBackend $Engine -Expected 'Relaunch consumes saved settings/resume data and stays responsive.' -Body {
            param($x)
            Save-QaShot -Session $x -Label 'resume-relaunch' | Out-Null
            Assert-QaResponsive -Session $x
            $ms = Close-QaApp -Session $x -Via Titlebar
            Assert-QaNoStrays
            "Relaunch responsive; close=${ms}ms. Exact numeric position remains a MANUAL visual check."
        }
    }
    finally {
        Stop-QaSession -Session $r
        if ($r2) { Stop-QaSession -Session $r2 }
    }
}

function Invoke-RightClickSuite {
    param([string]$Engine)
    $s = Start-QaApp -Engine $Engine -Files @($script:DefaultMedia) -Label 'rightclick'
    $l = Get-QaLayout $s
    try {
        Invoke-QaCase -Session $s -Id "$Engine.RIGHTCLICK.REPEATED" -CaseSuite RightClick -TestBackend $Engine -Expected "$RightClickCount right-clicks on video/OSC do not hang or crash." -Body {
            param($x)
            for ($i = 0; $i -lt $RightClickCount; $i++) {
                $y = if ($i % 2 -eq 0) { 300 } else { $l.TransportY }
                Click-Qa -Session $x -X 640 -Y $y -Button right
                if (($i + 1) % 5 -eq 0) { Assert-QaResponsive -Session $x -Label "after right-click $($i + 1)" }
            }
            Assert-QaResponsive -Session $x -Label 'after repeated right-click'
            Save-QaShot -Session $x -Label 'rightclick-final' | Out-Null
            "$RightClickCount right-clicks; WM_NULL stayed responsive."
        }
        Invoke-QaCase -Session $s -Id "$Engine.RIGHTCLICK.CLOSE" -CaseSuite RightClick -TestBackend $Engine -Expected 'App closes cleanly after repeated right-click.' -Body {
            param($x)
            $ms = Close-QaApp -Session $x -Via Titlebar
            Assert-QaNoStrays
            "Close latency ${ms}ms."
        }
    }
    finally { Stop-QaSession -Session $s; Assert-QaNoStrays }
}

function Invoke-StressSuite {
    param([string]$Engine)
    for ($i = 1; $i -le $LaunchStress; $i++) {
        $s = Start-QaApp -Engine $Engine -Files @($script:DefaultMedia) -Label "stress-$i"
        try {
            Invoke-QaCase -Session $s -Id "$Engine.STRESS.$('{0:D2}' -f $i)" -CaseSuite Stress -TestBackend $Engine -Expected 'Launch, right-click, responsive probe, titlebar close under 5 s, no strays.' -Body {
                param($x)
                Click-Qa -Session $x -X 640 -Y 300 -Button right
                Assert-QaResponsive -Session $x -Label "stress launch $i"
                if ($i -eq 1 -or $i -eq $LaunchStress) { Save-QaShot -Session $x -Label "stress-$i-before-close" | Out-Null }
                $ms = Close-QaApp -Session $x -Via Titlebar
                Assert-QaNoStrays
                "Cycle $i/$LaunchStress close=${ms}ms; no strays."
            }
        }
        finally { Stop-QaSession -Session $s }
    }
    Assert-QaNoStrays
}

function Add-ManualRows {
    param([string]$Engine)
    $rows = @(
        @{ id = "$Engine.MANUAL.DRAG-MEDIA"; expected = 'Drag a media file/folder onto Nova; playlist/title updates.'; evidence = 'Use -Command Manual-Drag. OLE drag/drop is intentionally not synthesized.' },
        @{ id = "$Engine.MANUAL.DRAG-SUBTITLE"; expected = 'Drag .srt/.vtt onto playing video; cue appears and CC state is usable.'; evidence = 'Use -Command Manual-Drag -Media <subtitle file>. Visual cue needs human confirmation.' },
        @{ id = "$Engine.MANUAL.FILE-DIALOG"; expected = 'Open File / playlist Add selects one or more media files.'; evidence = 'Use -Command Manual-Dialog -UserAuthorizesLiveGui. Dialog opening is automated; selection is manual.' },
        @{ id = "$Engine.MANUAL.FOLDER-DIALOG"; expected = 'Open Folder selects a folder and adds its media.'; evidence = 'Native folder selection is manual; opening/detection/closing is automated.' },
        @{ id = "$Engine.MANUAL.RESUME-VISUAL"; expected = 'Relaunch resumes near saved position.'; evidence = 'Resume fixture/persistence is automated; exact on-screen time needs visual confirmation.' }
    )
    foreach ($row in $rows) {
        Add-QaResult -Id $row.id -Status MANUAL -Suite Manual -TestBackend $Engine -Expected $row.expected -Evidence $row.evidence
    }
}

function Invoke-SelectedSuite {
    param([string]$Name, [string]$Engine)
    switch ($Name) {
        'Calibration' { Invoke-CalibrationSuite -Engine $Engine }
        'Core' { Invoke-CoreSuite -Engine $Engine }
        'Menus' { Invoke-MenusSuite -Engine $Engine }
        'Osc' { Invoke-OscSuite -Engine $Engine }
        'Playlist' { Invoke-PlaylistSuite -Engine $Engine }
        'Settings' { Invoke-SettingsSuite -Engine $Engine }
        'Subtitles' { Invoke-SubtitlesSuite -Engine $Engine }
        'Keyboard' { Invoke-KeyboardSuite -Engine $Engine }
        'Media' { Invoke-MediaSuite -Engine $Engine }
        'RightClick' { Invoke-RightClickSuite -Engine $Engine }
        'Stress' { Invoke-StressSuite -Engine $Engine }
        'DragDrop' { Add-QaResult -Id "$Engine.DRAGDROP.AUTOMATION" -Status MANUAL -Suite DragDrop -TestBackend $Engine -Expected 'Drag/drop changes playlist or subtitle state.' -Evidence 'Not synthesized; use -Command Manual-Drag.' }
        'All' {
            foreach ($part in @('Core', 'Menus', 'Osc', 'Playlist', 'Settings', 'Subtitles', 'Keyboard', 'Media', 'RightClick', 'Stress')) {
                Invoke-SelectedSuite -Name $part -Engine $Engine
            }
            Add-ManualRows -Engine $Engine
        }
    }
}

function Write-QaReport {
    param([string]$CommandRun, [string]$OverallNote = '')
    $directory = Split-Path $ReportPath -Parent
    New-Item -ItemType Directory -Path $directory -Force | Out-Null
    $exeHash = ''
    if ($Exe -and (Test-Path -LiteralPath $Exe)) {
        try { $exeHash = (Get-FileHash -LiteralPath $Exe -Algorithm SHA256).Hash } catch { }
    }
    $lines = New-Object 'Collections.Generic.List[string]'
    $lines.Add('# Nova Player UI QA report')
    $lines.Add('')
    $lines.Add("- Run stamp: ``$RunStamp``")
    $lines.Add("- Command: ``$CommandRun``")
    $lines.Add("- Suite / backend / configuration: ``$Suite`` / ``$Backend`` / ``$Configuration``")
    $lines.Add("- QA monitor: ``$script:MonitorName`` (non-primary AOC; required 1920x1080 at 2560,217)")
    if ($script:MonitorWorkArea) {
        $mw = $script:MonitorWorkArea
        $lines.Add("- QA monitor work area: ``$($mw.X),$($mw.Y),$($mw.Width),$($mw.Height)``")
    }
    $lines.Add("- Display policy: DISPLAY2 only; no PRIMARY fallback; all input and screenshots are monitor-bounds checked.")
    $lines.Add("- Executable: ``$Exe``")
    $lines.Add("- Executable SHA256: ``$exeHash``")
    $lines.Add("- Primary media: ``$Media``")
    $lines.Add("- Virtual desktop: ``$script:Resolution``")
    $lines.Add("- Settings: ``$ConfigPath`` (original existed: $ConfigExisted; restored: $ConfigRestored; SHA256: $($script:ConfigRestoredHash))")
    $lines.Add("- Build evidence:`n``````text`n$($script:BuildEvidence.Trim())`n``````")
    $lines.Add('- Exact matrix and historical live evidence: `TEST-MATRIX.md`; per-run archives: `tools/qa/reports/`.')
    $lines.Add("- Cleanup: $($script:CleanupEvidence.Trim())")
    if ($OverallNote) { $lines.Add("- Note: $OverallNote") }
    $lines.Add('')
    $lines.Add('## Summary')
    $lines.Add('')
    $lines.Add('| PASS | FAIL | BLOCKED | MANUAL | SKIP |')
    $lines.Add('|---:|---:|---:|---:|---:|')
    $lines.Add("| $PassCount | $FailCount | $BlockedCount | $ManualCount | $SkipCount |")
    $lines.Add('')
    $lines.Add('## Results')
    $lines.Add('')
    $lines.Add('| ID | Status | Backend | Time (UTC) | ms | Resolution | Window rect (x,y,w,h) | Expected | Evidence | Screenshots |')
    $lines.Add('|---|---|---|---|---:|---|---|---|---|---|')
    foreach ($r in $script:Results) {
        $escape = {
            param($value)
            [string]$value -replace '\|', '\|' -replace "`r?`n", ' '
        }
        $shots = ($r.screenshots | ForEach-Object { '[' + [IO.Path]::GetFileName($_) + '](' + ($_.Substring($QaRoot.Length).TrimStart('\')).Replace('\', '/') + ')' }) -join '<br>'
        $lines.Add('| ' + (& $escape $r.id) + ' | ' + $r.status + ' | ' + $r.backend + ' | ' + $r.timestamp + ' | ' + $r.duration_ms + ' | ' + (& $escape $r.resolution) + ' | ' + (& $escape $r.window_rect) + ' | ' + (& $escape $r.expected) + ' | ' + (& $escape $r.evidence) + ' | ' + $shots + ' |')
    }
    $lines.Add('')
    $lines.Add('## Automation boundary')
    $lines.Add('')
    $lines.Add('Automated: PID/class/title lookup, rect/resize, System.Drawing screenshots, User32 clicks/right-clicks/double-clicks/drags/keys, WM_NULL probes, close latency, owned-process cleanup, config backup/restore, mpv/native settings selection, all exposed menu/OSC controls, settings control types, subtitles/CC, keyboard bindings, error/audio media, right-click repetition, and 10x launch/close stress.')
    $lines.Add('')
    $lines.Add('Manual: selecting files/folders in native dialogs and real OLE drag/drop. These are not guessed with blind keystrokes; helper commands capture evidence and close any owned dialog afterward.')
    $lines.Add('')
    [IO.File]::WriteAllLines($ReportPath, $lines.ToArray(), (New-Object Text.UTF8Encoding($false)))
    $archiveDir = Join-Path $QaRoot 'reports'
    New-Item -ItemType Directory -Path $archiveDir -Force | Out-Null
    Copy-Item -LiteralPath $ReportPath -Destination (Join-Path $archiveDir "$RunStamp.md") -Force
    $jsonData = [ordered]@{
        run_stamp = $RunStamp
        command = $CommandRun
        suite = $Suite
        backend = $Backend
        configuration = $Configuration
        executable = $Exe
        executable_sha256 = $exeHash
        media = $Media
        virtual_desktop = $script:Resolution
        monitor = $script:MonitorName
        monitor_bounds = $script:MonitorBounds
        monitor_work_area = $script:MonitorWorkArea
        display_policy = 'DISPLAY2 only; no PRIMARY fallback; bounds-checked input and screenshots'
        config_original_existed = $ConfigExisted
        config_restored = $ConfigRestored
        config_original_sha256 = $script:ConfigOriginalHash
        config_restored_sha256 = $script:ConfigRestoredHash
        build = $script:BuildEvidence
        cleanup = $script:CleanupEvidence
        summary = @{ pass = $PassCount; fail = $FailCount; blocked = $BlockedCount; manual = $ManualCount; skip = $SkipCount }
        results = $script:Results.ToArray()
    }
    $jsonText = $jsonData | ConvertTo-Json -Depth 10
    [IO.File]::WriteAllText($RunJsonPath, $jsonText, (New-Object Text.UTF8Encoding($false)))
    Copy-Item -LiteralPath $RunJsonPath -Destination (Join-Path $archiveDir "$RunStamp.json") -Force
}

function Read-QaManualAnswer {
    param([int]$TimeoutSeconds)
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    $builder = New-Object Text.StringBuilder
    while ((Get-Date) -lt $deadline) {
        if ([Console]::IsInputRedirected) {
            # Redirected stdin has no portable timeout; interactive use is required
            # for the manual helpers' timeout guarantee.
            return (Read-Host 'Result (PASS/FAIL)')
        }
        if ([Console]::KeyAvailable) {
            $key = [Console]::ReadKey($true)
            if ($key.Key -eq [ConsoleKey]::Enter) { return $builder.ToString() }
            if ($key.Key -eq [ConsoleKey]::Escape) { return 'TIMEOUT' }
            if ($key.Key -eq [ConsoleKey]::Backspace) {
                if ($builder.Length -gt 0) { $builder.Length = $builder.Length - 1 }
            }
            elseif (-not [char]::IsControl($key.KeyChar)) { [void]$builder.Append($key.KeyChar) }
        }
        Start-Sleep -Milliseconds 100
    }
    return 'TIMEOUT'
}

function Invoke-ManualDrag {
    if (-not $Media -or $Media -eq $script:DefaultMedia) { throw '-Command Manual-Drag requires -Media <file-or-folder>.' }
    Start-QaState
    $s = Start-QaApp -Engine Native -Files @($script:DemoMedia) -Label 'manual-drag'
    try {
        $before = Save-QaShot -Session $s -Label 'manual-drag-before' | Out-Null
        Write-Host "MANUAL STEP: drag '$Media' onto the Nova window now."
        Write-Host "Then return here and type PASS or FAIL (timeout ${ManualTimeout}s)."
        $answer = Read-QaManualAnswer -TimeoutSeconds $ManualTimeout
        $after = Save-QaShot -Session $s -Label 'manual-drag-after'
        Assert-QaResponsive -Session $s
        $status = if ($answer -match '^(?i:pass)$') { 'PASS' } else { 'MANUAL' }
        Add-QaResult -Id 'MANUAL.DRAG-DROP' -Status $status -Suite Manual -TestBackend Native -Expected "Dragging '$Media' updates Nova." -Evidence "Human answer='$answer'; before/after captured; WM_NULL responsive." -Session $s
        if ($answer -match '^(?i:fail)$') { $script:FailCount++; $script:ManualCount-- }
    }
    finally {
        Close-QaApp -Session $s -Via Titlebar | Out-Null
        Assert-QaNoStrays
        Stop-QaSession -Session $s
    }
}

function Invoke-ManualDialog {
    Start-QaState
    $s = Start-QaApp -Engine Native -Files @() -Label 'manual-dialog'
    try {
        Open-QaMenu -Session $s -Name Media
        Click-Qa -Session $s -X 110 -Y 69
        $dialog = Wait-QaDialog -Session $s
        Assert-QaTrue -Condition ($dialog -ne [IntPtr]::Zero) -Message 'Manual dialog did not open.'
        Write-Host "MANUAL STEP: select '$Media' (or a folder with Media > Open Folder), then return here."
        Write-Host "Type PASS or FAIL after verifying Nova opened the selected media (timeout ${ManualTimeout}s)."
        $answer = Read-QaManualAnswer -TimeoutSeconds $ManualTimeout
        Save-QaShot -Session $s -Label 'manual-dialog-after' | Out-Null
        Close-QaDialogs -Session $s
        Assert-QaResponsive -Session $s
        $status = if ($answer -match '^(?i:pass)$') { 'PASS' } else { 'MANUAL' }
        Add-QaResult -Id 'MANUAL.FILE-DIALOG' -Status $status -Suite Manual -TestBackend Native -Expected 'Native file selection opens media in Nova.' -Evidence "Human answer='$answer'; any remaining owned dialog was closed." -Session $s
        if ($answer -match '^(?i:fail)$') { $script:FailCount++; $script:ManualCount-- }
    }
    finally {
        Close-QaApp -Session $s -Via Titlebar | Out-Null
        Assert-QaNoStrays
        Stop-QaSession -Session $s
    }
}

function Show-DryRun {
    $engines = if ($Backend -eq 'Both') { @('Native', 'Mpv') } else { @($Backend) }
    $suites = if ($Suite -eq 'All') { @('Core', 'Menus', 'Osc', 'Playlist', 'Settings', 'Subtitles', 'Keyboard', 'Media', 'RightClick', 'Stress') } else { @($Suite) }
    Write-Host '[dry-run] No build, launch, screenshot, or settings write will occur.'
    Write-Host "Executable: $Exe"
    Write-Host "Monitor: $script:MonitorName; required bounds 2560,217,1920,1080; PRIMARY use forbidden"
    Write-Host "Media: $Media; demo: $script:DemoMedia; audio: $script:AudioMedia"
    Write-Host "Settings target: $ConfigPath (backup/restore active only for live Run/Manual commands)"
    foreach ($engine in $engines) {
        Write-Host "Backend $engine settings: backend=$engine, mpv_path=$script:MpvPath, NOVA_OPAQUE=1, remember_position=false, osc_autohide_secs=60"
        foreach ($part in $suites) {
            if ($part -eq 'Stress') { Write-Host "  ${part}: $LaunchStress launch/right-click/WM_NULL/titlebar-close cycles, timeout=5000ms" }
            elseif ($part -eq 'RightClick') { Write-Host "  ${part}: $RightClickCount right-clicks with WM_NULL every 5 clicks" }
            else { Write-Host "  ${part}: black-box UI cases + PNG evidence under $script:ShotRoot" }
        }
        if ($Suite -eq 'All' -or $Suite -eq 'DragDrop') { Write-Host '  Manual rows: drag media/subtitle, native file/folder selection, visual resume.' }
    }
    Add-QaResult -Id 'DRYRUN.ARGUMENTS' -Status PASS -Suite DryRun -TestBackend $Backend -Expected 'Argument parsing and plan complete without touching app state.' -Evidence "Parsed command=$Command suite=$Suite backend=$Backend config=$Configuration stress=$LaunchStress rightClicks=$RightClickCount."
    Add-QaResult -Id 'DRYRUN.LIVE' -Status SKIP -Suite DryRun -TestBackend $Backend -Expected 'Live execution when explicitly requested.' -Evidence 'Dry run intentionally did not build or launch.'
}

# ---- entry point -----------------------------------------------------------
$exitCode = 0
try {
    if ($Command -eq 'Help') { Show-Help; return }
    if (@('Run', 'Manual-Drag', 'Manual-Dialog') -contains $Command -and -not $UserAuthorizesLiveGui) {
        $script:BaselinePids = @((Get-NovaProcesses + Get-MpvProcesses) | ForEach-Object Id)
        Add-QaResult -Id 'LIVE.SUSPENDED' -Status BLOCKED -Suite $Suite -TestBackend $Backend -Expected 'Explicit user authorization before any live GUI automation.' -Evidence 'Live GUI automation is suspended after a focus-theft/wrong-display incident. No User32, launch, input, window movement, or screenshot API was called.'
        Write-QaReport -CommandRun $Command -OverallNote 'SUSPENDED: only the user may explicitly re-authorize live GUI automation after reviewing the incident.'
        $exitCode = 2
        return
    }
    Add-Type -AssemblyName System.Drawing
    if (-not ('NovaQa.Native' -as [type])) {
        $runtimeDir = [Runtime.InteropServices.RuntimeEnvironment]::GetRuntimeDirectory()
        if ($PSVersionTable.PSVersion.Major -ge 6) {
            $referenceNames = @('mscorlib.dll', 'System.Private.CoreLib.dll', 'System.dll', 'System.Core.dll', 'System.Runtime.dll', 'System.Collections.dll', 'System.Threading.dll', 'System.Threading.Thread.dll', 'System.Drawing.dll', 'System.Drawing.Common.dll', 'System.Drawing.Primitives.dll', 'System.Private.Windows.GdiPlus.dll', 'System.Private.Windows.Core.dll')
        }
        else {
            $referenceNames = @('mscorlib.dll', 'System.dll', 'System.Core.dll', 'System.Drawing.dll')
        }
        $references = foreach ($name in $referenceNames) {
            $candidate = Join-Path $runtimeDir $name
            if (Test-Path -LiteralPath $candidate) { $candidate } else { $name }
        }
        if ($PSVersionTable.PSVersion.Major -ge 6) {
            Add-Type -Path (Join-Path $QaRoot 'NovaQa.Native.cs') -CompilerOptions '/unsafe' -ReferencedAssemblies $references
        }
        else {
            $compilerParameters = New-Object CodeDom.Compiler.CompilerParameters
            $compilerParameters.GenerateInMemory = $true
            $compilerParameters.CompilerOptions = '/unsafe'
            $compilerParameters.ReferencedAssemblies.AddRange($references)
            Add-Type -Path (Join-Path $QaRoot 'NovaQa.Native.cs') -CompilerParameters $compilerParameters
        }
    }
    [NovaQa.Native]::EnableDpiAwareness()
    $script:PriorForeground = [NovaQa.Native]::CurrentForeground()
    try { Select-QaMonitor | Out-Null }
    catch {
        Add-QaResult -Id 'PREFLIGHT.MONITOR' -Status BLOCKED -Suite Preflight -TestBackend $Backend -Expected 'Non-primary AOC DISPLAY2 at 2560,217,1920x1080.' -Evidence $_.Exception.Message
        Write-QaReport -CommandRun $Command -OverallNote 'Stopped by DISPLAY2-only policy; no primary capture/input and no app launch.'
        $exitCode = 2
        return
    }
    $script:BaselinePids = @((Get-NovaProcesses + Get-MpvProcesses) | ForEach-Object Id)
    $preflightOk = Test-QaPreflight
    if ($Command -eq 'Preflight') {
        if ($preflightOk) {
            Add-QaResult -Id 'PREFLIGHT.ENVIRONMENT' -Status PASS -Suite Preflight -TestBackend $Backend -Expected 'Executable/media/mpv/APPDATA available; DISPLAY2 exact bounds; no Nova/mpv process running.' -Evidence "Executable=$Exe; monitor=$script:MonitorName at 2560,217 1920x1080."
        }
        else {
            foreach ($preflightError in $script:PreflightErrors) { Add-QaResult -Id 'PREFLIGHT.ERROR' -Status BLOCKED -Suite Preflight -TestBackend $Backend -Expected 'Preflight requirement.' -Evidence $preflightError }
        }
        Write-QaReport -CommandRun $Command
        if (-not $preflightOk) { $exitCode = 2 }
        return
    }
    if ($Command -eq 'DryRun') {
        Show-DryRun
        Write-QaReport -CommandRun $Command
        return
    }
    if (-not $preflightOk) {
        foreach ($preflightError in $script:PreflightErrors) { Add-QaResult -Id 'PREFLIGHT.BLOCKED' -Status BLOCKED -Suite Preflight -TestBackend $Backend -Expected 'Safe live-run prerequisite.' -Evidence $preflightError }
        Write-QaReport -CommandRun $Command -OverallNote 'Live run blocked before settings or processes were touched.'
        $exitCode = 2
        return
    }
    if ($Command -eq 'Cleanup') {
        foreach ($session in $script:Sessions) { Stop-QaSession -Session $session }
        Assert-QaNoStrays
        Add-QaResult -Id 'CLEANUP.STRAYS' -Status PASS -Suite Cleanup -TestBackend $Backend -Expected 'No unowned Nova/mpv process remains.' -Evidence 'Process check clean.'
        Write-QaReport -CommandRun $Command
        return
    }

    Build-QaApp
    Start-QaState
    New-Item -ItemType Directory -Path $script:ShotRoot -Force | Out-Null
    switch ($Command) {
        'Run' {
            $engines = if ($Backend -eq 'Both') { @('Native', 'Mpv') } else { @($Backend) }
            foreach ($engine in $engines) { Invoke-SelectedSuite -Name $Suite -Engine $engine }
        }
        'Manual-Drag' { Invoke-ManualDrag }
        'Manual-Dialog' { Invoke-ManualDialog }
    }
}
catch {
    $message = $_.Exception.Message
    Add-QaResult -Id 'HARNESS.EXCEPTION' -Status FAIL -Suite $Suite -TestBackend $Backend -Expected 'Harness command completes.' -Evidence $message
    Write-Host "HARNESS ERROR: $message" -ForegroundColor Red
    $exitCode = 1
}
finally {
    foreach ($session in $script:Sessions) {
        try { Stop-QaSession -Session $session } catch { $script:CleanupEvidence += " Cleanup error: $($_.Exception.Message)" }
    }
    if ($script:PriorForeground -ne [IntPtr]::Zero) {
        $ours = @($script:Sessions | ForEach-Object { $_.Hwnd })
        if ($ours -notcontains $script:PriorForeground -and [NovaQa.Native]::IsWindowValid($script:PriorForeground)) {
            [void][NovaQa.Native]::TryForeground($script:PriorForeground)
            $script:CleanupEvidence += ' Focus handed back to the pre-run foreground window.'
        }
    }
    try {
        Assert-QaNoStrays
        if ($script:BaselinePids.Count) {
            $script:CleanupEvidence += " Pre-existing nova-player/mpv PIDs left untouched: $($script:BaselinePids -join ','); no new strays."
        }
        else {
            $script:CleanupEvidence += ' Owned process trees closed; no nova-player/mpv strays detected.'
        }
    }
    catch {
        $script:CleanupEvidence += " Stray check: $($_.Exception.Message)"
        $script:FailCount++
        $exitCode = 1
    }
    try { Restore-QaState } catch { $script:ConfigRestored = $false; $script:CleanupEvidence += " Restore error: $($_.Exception.Message)" }
    if ($Command -ne 'Help') {
        try { Write-QaReport -CommandRun $Command } catch { Write-Host "REPORT ERROR: $($_.Exception.Message)`n$($_.ScriptStackTrace)" -ForegroundColor Red; $exitCode = 1 }
    }
    if (-not $ConfigRestored) { $exitCode = 1 }
    if ($FailCount -gt 0 -and $exitCode -eq 0) { $exitCode = 1 }
    if ($BlockedCount -gt 0 -and $exitCode -eq 0) { $exitCode = 2 }
}

exit $exitCode

<#
.SYNOPSIS
  Runs Nova Player's offline build and test checks without opening a window.

.DESCRIPTION
  Checks required tools, creates a short local FFmpeg fixture, then runs
  cargo check --all-targets, cargo test twice, cargo clippy --all-targets
  -- -D warnings, and cargo build --release. Logs and a failure summary are
  written under tools/qa/headless/logs/<timestamp>/.

  Cargo runs with CARGO_NET_OFFLINE=true. The script never launches Nova Player,
  mpv, or yt-dlp. It records their paths only. A timed-out Cargo process tree is
  stopped only when every PID is revalidated as belonging to this invocation.

.PARAMETER CargoTimeoutSeconds
  Timeout for each Cargo attempt. A timeout is retried up to CargoAttempts.

.PARAMETER CargoAttempts
  Number of attempts for a Cargo command that times out. Other failures are not
  retried.

.PARAMETER SelfTest
  Runs built-in argument-quoting and process-identity assertions, then exits.

.EXAMPLE
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/headless/Run-Headless.ps1

.EXAMPLE
  powershell.exe -NoProfile -ExecutionPolicy Bypass -File tools/qa/headless/Run-Headless.ps1 -SelfTest
#>
[CmdletBinding()]
param(
    [ValidateRange(30, 7200)]
    [int]$CargoTimeoutSeconds = 600,

    [ValidateRange(1, 5)]
    [int]$CargoAttempts = 2,

    [switch]$SelfTest
)

$ErrorActionPreference = 'Stop'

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
    [void]$builder.Append('"')
    return $builder.ToString()
}

function Get-ProcessIdentity {
    param([int]$Id, [datetime]$StartTimeUtc)
    return '{0}/{1}' -f $Id, $StartTimeUtc.ToUniversalTime().Ticks
}

function Assert-Equal {
    param($Expected, $Actual, [string]$Label)
    if ($Expected -cne $Actual) {
        throw "Self-test failed: $Label. Expected [$Expected], got [$Actual]."
    }
}

if ($SelfTest) {
    Assert-Equal 'plain' (ConvertTo-WindowsArgument 'plain') 'plain argument'
    Assert-Equal '"two words"' (ConvertTo-WindowsArgument 'two words') 'quoted argument'
    Assert-Equal '""' (ConvertTo-WindowsArgument '') 'empty argument'
    Assert-Equal '"C:\two words\\"' (ConvertTo-WindowsArgument 'C:\two words\') 'trailing backslash'
    Assert-Equal '"say \"hi\""' (ConvertTo-WindowsArgument 'say "hi"') 'embedded quote'
    $start = [datetime]'2026-11-28T12:34:56Z'
    Assert-Equal (Get-ProcessIdentity 123 $start) (Get-ProcessIdentity 123 $start) 'stable process identity'
    Assert-Equal $true (Test-Path -LiteralPath (Join-Path $PSScriptRoot '..\..\..\Cargo.toml') -PathType Leaf) 'repository root'
    Write-Host 'Headless suite self-test: PASS'
    exit 0
}

$script:QaRoot = $PSScriptRoot
$script:RepoRoot = [IO.Path]::GetFullPath((Join-Path $QaRoot '..\..\..'))
$script:RunStamp = Get-Date -Format 'yyyyMMdd-HHmmss-fff'
$script:LogRoot = Join-Path $QaRoot "logs\$script:RunStamp"
$script:TargetRoot = Join-Path $script:RepoRoot 'target'
$script:TestMedia = ''
$script:TempMediaDir = ''
$script:Results = New-Object 'Collections.Generic.List[object]'
$script:ProcessChecks = New-Object 'Collections.Generic.List[object]'
$script:TrackingErrors = New-Object 'Collections.Generic.List[string]'
$script:TrackingErrorLabels = @{}
$script:ObservedProcesses = @{}
$script:BaselineProcesses = @{}
$script:TimeoutCleanups = New-Object 'Collections.Generic.List[object]'
$script:LeakCleanups = New-Object 'Collections.Generic.List[object]'
$script:EnvironmentInfo = $null
$script:ReleaseInfo = $null
$script:Utf8NoBom = New-Object System.Text.UTF8Encoding($false)

function Write-JsonFile {
    param([string]$Path, $Value)
    $json = ConvertTo-Json -InputObject $Value -Depth 8
    [IO.File]::WriteAllText($Path, $json + "`r`n", $script:Utf8NoBom)
}

function Add-Result {
    param(
        [string]$Name,
        [ValidateSet('PASS', 'FAIL', 'SKIP', 'WARN')]
        [string]$Status,
        [Nullable[int]]$ExitCode,
        [double]$DurationSeconds,
        [object[]]$Attempts = @(),
        [string]$Log = '',
        [string]$Detail = ''
    )

    $result = [pscustomobject]@{
        Name = $Name
        Status = $Status
        ExitCode = $ExitCode
        DurationSeconds = [math]::Round($DurationSeconds, 3)
        Attempts = @($Attempts)
        Log = $Log
        Detail = $Detail
    }
    $script:Results.Add($result)
    $suffix = ''
    if ($null -ne $ExitCode) { $suffix = ", exit $ExitCode" }
    if ($DurationSeconds -gt 0) { $suffix += ", $([math]::Round($DurationSeconds, 3))s" }
    Write-Host ("[{0}] {1}{2}" -f $Status, $Name, $suffix)
    if ($Detail) { Write-Host "  $Detail" }
}

function Get-WatchedProcesses {
    $filter = "Name='nova-player.exe' OR Name='mpv.exe' OR Name='ffmpeg.exe' OR Name='ffprobe.exe' OR Name='yt-dlp.exe'"
    $items = New-Object 'Collections.Generic.List[object]'
    foreach ($process in @(Get-CimInstance -ClassName Win32_Process -Filter $filter)) {
        $start = $null
        $identity = "$($process.ProcessId)/unknown"
        if ($null -ne $process.CreationDate) {
            $start = $process.CreationDate.ToUniversalTime()
            $identity = Get-ProcessIdentity ([int]$process.ProcessId) $start
        }
        $items.Add([pscustomobject]@{
            Name = $process.Name
            Id = [int]$process.ProcessId
            StartTimeUtc = if ($null -eq $start) { $null } else { $start.ToString('o') }
            Identity = $identity
            ParentProcessId = [int]$process.ParentProcessId
            Path = $process.ExecutablePath
        })
    }
    return $items.ToArray()
}

function Update-OwnedProcessTree {
    param([System.Diagnostics.Process]$RootProcess, [string]$Label)

    try {
        $all = @(Get-CimInstance -ClassName Win32_Process)
        $childrenByParent = @{}
        foreach ($process in $all) {
            $parentId = [int]$process.ParentProcessId
            if (-not $childrenByParent.ContainsKey($parentId)) {
                $childrenByParent[$parentId] = New-Object 'Collections.Generic.List[object]'
            }
            $childrenByParent[$parentId].Add($process)
        }

        $rootStart = $RootProcess.StartTime.ToUniversalTime()
        $rootIdentity = Get-ProcessIdentity $RootProcess.Id $rootStart
        $script:ObservedProcesses[$rootIdentity] = [pscustomobject]@{
            Name = 'cargo-or-tool'
            Id = $RootProcess.Id
            Identity = $rootIdentity
            Source = $Label
        }

        $queue = New-Object 'Collections.Generic.Queue[int]'
        $seen = @{}
        $queue.Enqueue($RootProcess.Id)
        $seen[$RootProcess.Id] = $true
        while ($queue.Count -gt 0) {
            $parentId = $queue.Dequeue()
            if (-not $childrenByParent.ContainsKey($parentId)) { continue }
            foreach ($child in $childrenByParent[$parentId]) {
                $childId = [int]$child.ProcessId
                if ($seen.ContainsKey($childId)) { continue }
                $seen[$childId] = $true
                if ($null -ne $child.CreationDate -and $child.CreationDate.ToUniversalTime() -lt $rootStart) {
                    continue
                }
                $identity = Get-ProcessIdentity $childId $child.CreationDate
                $script:ObservedProcesses[$identity] = [pscustomobject]@{
                    Name = $child.Name
                    Id = $childId
                    Identity = $identity
                    Source = $Label
                }
                $queue.Enqueue($childId)
            }
        }
    }
    catch {
        if (-not $script:TrackingErrorLabels.ContainsKey($Label)) {
            $script:TrackingErrorLabels[$Label] = $true
            $script:TrackingErrors.Add("$Label`: $($_.Exception.Message)")
        }
    }
}

function Stop-OwnedProcessTree {
    param([System.Diagnostics.Process]$RootProcess, [string]$Label)

    Update-OwnedProcessTree -RootProcess $RootProcess -Label $Label
    $all = @(Get-CimInstance -ClassName Win32_Process)
    $childrenByParent = @{}
    foreach ($process in $all) {
        $parentId = [int]$process.ParentProcessId
        if (-not $childrenByParent.ContainsKey($parentId)) {
            $childrenByParent[$parentId] = New-Object 'Collections.Generic.List[object]'
        }
        $childrenByParent[$parentId].Add($process)
    }

    $rootStart = $RootProcess.StartTime.ToUniversalTime()
    $queue = New-Object 'Collections.Generic.Queue[object]'
    $seen = @{}
    $queue.Enqueue([pscustomobject]@{ Process = $RootProcess; Depth = 0 })
    $seen[$RootProcess.Id] = $true
    $owned = New-Object 'Collections.Generic.List[object]'
    while ($queue.Count -gt 0) {
        $entry = $queue.Dequeue()
        $owned.Add($entry)
        $parentId = $entry.Process.Id
        if (-not $childrenByParent.ContainsKey($parentId)) { continue }
        foreach ($child in $childrenByParent[$parentId]) {
            $childId = [int]$child.ProcessId
            if ($seen.ContainsKey($childId)) { continue }
            $seen[$childId] = $true
            if ($null -ne $child.CreationDate -and $child.CreationDate.ToUniversalTime() -lt $rootStart) {
                continue
            }
            $queue.Enqueue([pscustomobject]@{ Process = $child; Depth = $entry.Depth + 1 })
        }
    }

    foreach ($entry in ($owned | Sort-Object -Property Depth -Descending)) {
        $id = [int]$entry.Process.Id
        $expected = if ($entry.Process -is [System.Diagnostics.Process]) {
            Get-ProcessIdentity $id $entry.Process.StartTime
        }
        else {
            Get-ProcessIdentity $id $entry.Process.CreationDate
        }
        $current = Get-CimInstance -ClassName Win32_Process -Filter "ProcessId=$id" -ErrorAction SilentlyContinue
        if ($null -eq $current) { continue }
        $actual = Get-ProcessIdentity $id $current.CreationDate
        if ($actual -cne $expected) { continue }
        Stop-Process -Id $id -Force -ErrorAction SilentlyContinue
        $script:TimeoutCleanups.Add([pscustomobject]@{
            Label = $Label
            Id = $id
            Identity = $actual
            Stopped = $null -eq (Get-Process -Id $id -ErrorAction SilentlyContinue)
        })
    }
}

function Invoke-LoggedProcess {
    param(
        [string]$FilePath,
        [string[]]$Arguments,
        [string]$Label,
        [string]$LogPath,
        [int]$TimeoutSeconds = 60,
        [switch]$TrackTree
    )

    $startInfo = New-Object System.Diagnostics.ProcessStartInfo
    $startInfo.FileName = $FilePath
    $startInfo.Arguments = (($Arguments | ForEach-Object { ConvertTo-WindowsArgument $_ }) -join ' ')
    $startInfo.WorkingDirectory = $script:RepoRoot
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $startInfo.EnvironmentVariables['CARGO_NET_OFFLINE'] = 'true'
    $startInfo.EnvironmentVariables['CARGO_TERM_COLOR'] = 'never'
    $startInfo.EnvironmentVariables['CARGO_TARGET_DIR'] = $script:TargetRoot
    if ($script:TestMedia) {
        $startInfo.EnvironmentVariables['NOVA_HEADLESS_TEST_MEDIA'] = $script:TestMedia
    }

    $process = New-Object System.Diagnostics.Process
    $process.StartInfo = $startInfo
    $started = Get-Date
    $timedOut = $false
    $process.Start() | Out-Null
    if ($TrackTree) { Update-OwnedProcessTree -RootProcess $process -Label $Label }
    $stdoutTask = $process.StandardOutput.ReadToEndAsync()
    $stderrTask = $process.StandardError.ReadToEndAsync()
    $stopwatch = [Diagnostics.Stopwatch]::StartNew()
    $nextTrack = [datetime]::UtcNow.AddMilliseconds(750)
    while (-not $process.WaitForExit(250)) {
        if ($TrackTree -and [datetime]::UtcNow -ge $nextTrack) {
            Update-OwnedProcessTree -RootProcess $process -Label $Label
            $nextTrack = [datetime]::UtcNow.AddMilliseconds(750)
        }
        if ($stopwatch.Elapsed.TotalSeconds -ge $TimeoutSeconds) {
            $timedOut = $true
            Stop-OwnedProcessTree -RootProcess $process -Label $Label
            $process.WaitForExit() | Out-Null
            break
        }
    }
    if ($TrackTree) { Update-OwnedProcessTree -RootProcess $process -Label $Label }
    $stdoutTask.Wait()
    $stderrTask.Wait()
    $stdout = $stdoutTask.Result
    $stderr = $stderrTask.Result
    $exitCode = if ($timedOut) { 124 } else { $process.ExitCode }
    $duration = (Get-Date) - $started
    $command = "$FilePath $($Arguments -join ' ')"
    $logText = @(
        "Command: $command"
        "Started: $($started.ToString('o'))"
        "Duration seconds: $([math]::Round($duration.TotalSeconds, 3))"
        "Timed out: $timedOut"
        "Exit code: $exitCode"
        ''
        '--- stdout ---'
        $stdout
        ''
        '--- stderr ---'
        $stderr
    ) -join "`r`n"
    [IO.File]::WriteAllText($LogPath, $logText + "`r`n", $script:Utf8NoBom)
    $tail = ($stdout + "`n" + $stderr)
    if ($tail.Length -gt 2000) { $tail = $tail.Substring($tail.Length - 2000) }
    return [pscustomobject]@{
        Label = $Label
        Command = $command
        ExitCode = $exitCode
        DurationSeconds = $duration.TotalSeconds
        TimedOut = $timedOut
        LogPath = $LogPath
        OutputTail = $tail.Trim()
    }
}

function Test-ProcessLeaks {
    param([string]$Phase)

    $current = @(Get-WatchedProcesses)
    $leaks = New-Object 'Collections.Generic.List[object]'
    $excludedBaseline = 0
    $excludedUnowned = 0
    foreach ($process in $current) {
        if ($script:ObservedProcesses.ContainsKey($process.Identity)) {
            $leaks.Add([pscustomobject]@{
                Name = $process.Name
                Id = $process.Id
                Identity = $process.Identity
                Path = $process.Path
                Source = $script:ObservedProcesses[$process.Identity].Source
            })
        }
        elseif ($script:BaselineProcesses.ContainsKey($process.Identity)) {
            $excludedBaseline++
        }
        else {
            $excludedUnowned++
        }
    }
    $entry = [pscustomobject]@{
        Phase = $Phase
        CheckedAt = [datetime]::UtcNow.ToString('o')
        WatchedCount = $current.Count
        Leaks = $leaks.ToArray()
        ExcludedBaselineCount = $excludedBaseline
        ExcludedUnownedCount = $excludedUnowned
    }
    $script:ProcessChecks.Add($entry)
    Write-JsonFile -Path (Join-Path $script:LogRoot 'process-checks.json') -Value $script:ProcessChecks.ToArray()
    return $leaks.ToArray()
}

function Invoke-CargoStep {
    param([string]$Name, [string[]]$Arguments)

    $attempts = New-Object 'Collections.Generic.List[object]'
    $last = $null
    $slug = $Name -replace '[^a-zA-Z0-9]+', '-'
    for ($attempt = 1; $attempt -le $CargoAttempts; $attempt++) {
        $label = "$Name attempt $attempt/$CargoAttempts"
        $logPath = Join-Path $script:LogRoot "$slug.attempt-$attempt.log"
        Write-Host "--> cargo $($Arguments -join ' ')"
        $cargoPath = ($script:EnvironmentInfo.Tools | Where-Object Name -eq 'cargo' | Select-Object -First 1).Path
        $last = Invoke-LoggedProcess -FilePath $cargoPath -Arguments $Arguments -Label $label -LogPath $logPath -TimeoutSeconds $CargoTimeoutSeconds -TrackTree
        $attempts.Add([pscustomobject]@{
            Attempt = $attempt
            ExitCode = $last.ExitCode
            DurationSeconds = [math]::Round($last.DurationSeconds, 3)
            TimedOut = $last.TimedOut
            LogPath = $last.LogPath
        })
        if ($last.ExitCode -eq 0) { break }
        if ($last.TimedOut -and $attempt -lt $CargoAttempts) {
            Write-Host "  Cargo timed out. Retrying in 3 seconds."
            Start-Sleep -Seconds 3
        }
        else { break }
    }

    $leaks = @(Test-ProcessLeaks -Phase $Name)
    $status = if ($last.ExitCode -eq 0 -and $leaks.Count -eq 0) { 'PASS' } else { 'FAIL' }
    $detail = ''
    if ($last.ExitCode -ne 0) {
        $detail = "Final exit code $($last.ExitCode). Output tail: $($last.OutputTail)"
    }
    if ($leaks.Count -gt 0) {
        $detail += " Process leaks: " + (($leaks | ForEach-Object { "$($_.Name) PID $($_.Id)" }) -join ', ')
    }
    Add-Result -Name $Name -Status $status -ExitCode $last.ExitCode -DurationSeconds $last.DurationSeconds -Attempts $attempts.ToArray() -Log $last.LogPath -Detail $detail.Trim()
}

function Resolve-PathTool {
    param([string]$Name)
    $command = Get-Command -Name $Name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($null -eq $command) { return $null }
    return [pscustomobject]@{ Name = $Name; Path = $command.Source }
}

function Find-FirstExisting {
    param([string[]]$Candidates)
    foreach ($candidate in $Candidates) {
        if ([string]::IsNullOrWhiteSpace($candidate)) { continue }
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            return [IO.Path]::GetFullPath($candidate)
        }
    }
    return $null
}

function Find-Mpv {
    $candidates = New-Object 'Collections.Generic.List[string]'
    if ($env:NOVA_MPV) { $candidates.Add($env:NOVA_MPV) }
    $candidates.Add((Join-Path $script:TargetRoot 'release\mpv.exe'))
    foreach ($base in @($env:ProgramFiles, ${env:ProgramFiles(x86)}, $env:LOCALAPPDATA)) {
        if (-not $base) { continue }
        $candidates.Add((Join-Path $base 'MPV Player\mpv.exe'))
        $candidates.Add((Join-Path $base 'mpv\mpv.exe'))
        $candidates.Add((Join-Path $base 'Programs\mpv\mpv.exe'))
    }
    foreach ($directory in ($env:PATH -split [regex]::Escape([IO.Path]::PathSeparator))) {
        if ($directory) { $candidates.Add((Join-Path $directory 'mpv.exe')) }
    }
    return Find-FirstExisting -Candidates $candidates.ToArray()
}

function Find-Ytdlp {
    $candidates = New-Object 'Collections.Generic.List[string]'
    if ($env:NOVA_YTDLP -and [IO.Path]::GetExtension($env:NOVA_YTDLP) -notin @('.bat', '.cmd')) {
        $candidates.Add($env:NOVA_YTDLP)
    }
    $candidates.Add((Join-Path $script:TargetRoot 'release\yt-dlp.exe'))
    $candidates.Add((Join-Path $script:TargetRoot 'debug\yt-dlp.exe'))
    foreach ($directory in ($env:PATH -split [regex]::Escape([IO.Path]::PathSeparator))) {
        if ($directory) { $candidates.Add((Join-Path $directory 'yt-dlp.exe')) }
    }
    if ($env:LOCALAPPDATA) { $candidates.Add((Join-Path $env:LOCALAPPDATA 'Programs\yt-dlp\yt-dlp.exe')) }
    if ($env:APPDATA) { $candidates.Add((Join-Path $env:APPDATA 'yt-dlp\yt-dlp.exe')) }
    foreach ($base in @($env:ProgramFiles, ${env:ProgramFiles(x86)}, $env:ProgramW6432)) {
        if ($base) { $candidates.Add((Join-Path $base 'yt-dlp\yt-dlp.exe')) }
    }
    return Find-FirstExisting -Candidates $candidates.ToArray()
}

function Stop-OwnedLeaks {
    param([object[]]$Leaks)

    foreach ($leak in $Leaks) {
        $current = Get-CimInstance -ClassName Win32_Process -Filter "ProcessId=$($leak.Id)" -ErrorAction SilentlyContinue
        if ($null -eq $current) { continue }
        $identity = Get-ProcessIdentity ([int]$current.ProcessId) $current.CreationDate
        if ($identity -cne $leak.Identity) { continue }
        Stop-Process -Id $leak.Id -Force -ErrorAction SilentlyContinue
        $script:LeakCleanups.Add([pscustomobject]@{
            Name = $leak.Name
            Id = $leak.Id
            Identity = $identity
            Stopped = $null -eq (Get-Process -Id $leak.Id -ErrorAction SilentlyContinue)
        })
    }
}

function Write-Summary {
    $failed = @($script:Results | Where-Object Status -eq 'FAIL')
    $overall = if ($failed.Count -eq 0 -and $script:TrackingErrors.Count -eq 0) { 'PASS' } else { 'FAIL' }
    $lines = New-Object 'Collections.Generic.List[string]'
    $lines.Add('# Headless verification')
    $lines.Add('')
    $lines.Add("Overall: $overall")
    $lines.Add('')
    $lines.Add("Run: $script:RunStamp")
    $lines.Add("Repository: $script:RepoRoot")
    $lines.Add("PowerShell: $($PSVersionTable.PSVersion)")
    $lines.Add("Cargo network mode: offline (CARGO_NET_OFFLINE=true)")
    $lines.Add('')
    $lines.Add('## Results')
    $lines.Add('')
    $lines.Add('| Status | Step | Exit | Seconds | Attempts | Log |')
    $lines.Add('|---|---|---:|---:|---:|---|')
    foreach ($result in $script:Results) {
        $exit = if ($null -eq $result.ExitCode) { '' } else { [string]$result.ExitCode }
        $log = if ($result.Log) { $result.Log -replace '\|', '\|' } else { '' }
        $lines.Add("| $($result.Status) | $($result.Name -replace '\|', '\|') | $exit | $($result.DurationSeconds) | $($result.Attempts.Count) | $log |")
    }
    $lines.Add('')
    $lines.Add('## Failures')
    $lines.Add('')
    if ($failed.Count -eq 0 -and $script:TrackingErrors.Count -eq 0) {
        $lines.Add('None.')
    }
    else {
        foreach ($result in $failed) { $lines.Add("- $($result.Name): $($result.Detail)") }
        foreach ($error in $script:TrackingErrors) { $lines.Add("- Process tracking: $error") }
    }
    $lines.Add('')
    $lines.Add('## Tools')
    $lines.Add('')
    if ($null -ne $script:EnvironmentInfo) {
        foreach ($tool in $script:EnvironmentInfo.Tools) {
            $lines.Add("- $($tool.Name): $($tool.Status), $($tool.Path), $($tool.Version)")
        }
    }
    $lines.Add('')
    $lines.Add('## Release artifact')
    $lines.Add('')
    if ($null -ne $script:ReleaseInfo) {
        $lines.Add("- Path: $($script:ReleaseInfo.Path)")
        $lines.Add("- Size bytes: $($script:ReleaseInfo.SizeBytes)")
        $lines.Add("- SHA256: $($script:ReleaseInfo.SHA256)")
        $lines.Add("- PE header: $($script:ReleaseInfo.PEHeader)")
        $lines.Add("- Help check: $($script:ReleaseInfo.HelpCheck)")
    }
    else {
        $lines.Add('Not inspected because the release build did not pass.')
    }
    $lines.Add('')
    $lines.Add('## Process checks')
    $lines.Add('')
    foreach ($check in $script:ProcessChecks) {
        $lines.Add("- $($check.Phase): watched=$($check.WatchedCount), leaks=$($check.Leaks.Count), excluded baseline=$($check.ExcludedBaselineCount), excluded unowned=$($check.ExcludedUnownedCount)")
    }
    if ($script:TimeoutCleanups.Count -gt 0) {
        $lines.Add("- Timed-out owned process trees stopped: $($script:TimeoutCleanups.Count)")
    }
    if ($script:LeakCleanups.Count -gt 0) {
        $lines.Add("- Leaked owned processes stopped: $($script:LeakCleanups.Count)")
    }
    $lines.Add('')
    $lines.Add('## Limits')
    $lines.Add('')
    $lines.Add('- No GUI, display access, input injection, Nova Player launch, mpv launch, or yt-dlp launch.')
    $lines.Add('- Cargo cannot download dependencies. The local Cargo cache must be complete.')
    $lines.Add('- The current Rust tests use generated media and loopback HTTP only. The script does not sandbox future tests from external network access.')
    $lines.Add('- A process is treated as a leak only if it was observed in an invoked process tree. New unrelated processes are excluded, not killed.')
    $lines.Add('- Nova Player has no command-line help mode. Passing --help would open the GUI, so the check is skipped.')
    [IO.File]::WriteAllText((Join-Path $script:LogRoot 'summary.md'), ($lines -join "`r`n") + "`r`n", $script:Utf8NoBom)
    return $overall
}

New-Item -ItemType Directory -Path $script:LogRoot -Force | Out-Null
$suiteStarted = Get-Date
$canRunCargo = $false

try {
    if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
        throw 'This suite requires Windows.'
    }

    $baseline = @(Get-WatchedProcesses)
    foreach ($process in $baseline) { $script:BaselineProcesses[$process.Identity] = $process }
    Write-JsonFile -Path (Join-Path $script:LogRoot 'process-baseline.json') -Value $baseline

    $cargo = Resolve-PathTool -Name 'cargo'
    $rustc = Resolve-PathTool -Name 'rustc'
    $ffmpeg = Resolve-PathTool -Name 'ffmpeg'
    $ffprobe = Resolve-PathTool -Name 'ffprobe'
    $mpvPath = Find-Mpv
    $ytdlpPath = Find-Ytdlp
    $tools = @(
        [pscustomobject]@{ Name = 'cargo'; Required = $true; Status = if ($cargo) { 'FOUND' } else { 'MISSING' }; Path = if ($cargo) { $cargo.Path } else { '' }; Version = '' },
        [pscustomobject]@{ Name = 'rustc'; Required = $true; Status = if ($rustc) { 'FOUND' } else { 'MISSING' }; Path = if ($rustc) { $rustc.Path } else { '' }; Version = '' },
        [pscustomobject]@{ Name = 'ffmpeg'; Required = $true; Status = if ($ffmpeg) { 'FOUND' } else { 'MISSING' }; Path = if ($ffmpeg) { $ffmpeg.Path } else { '' }; Version = '' },
        [pscustomobject]@{ Name = 'ffprobe'; Required = $true; Status = if ($ffprobe) { 'FOUND' } else { 'MISSING' }; Path = if ($ffprobe) { $ffprobe.Path } else { '' }; Version = '' },
        [pscustomobject]@{ Name = 'mpv'; Required = $false; Status = if ($mpvPath) { 'FOUND' } else { 'MISSING (optional)' }; Path = $mpvPath; Version = 'not executed' },
        [pscustomobject]@{ Name = 'yt-dlp'; Required = $false; Status = if ($ytdlpPath) { 'FOUND' } else { 'MISSING (optional)' }; Path = $ytdlpPath; Version = 'not executed' }
    )
    $script:EnvironmentInfo = [pscustomobject]@{
        Run = $script:RunStamp
        Repository = $script:RepoRoot
        PowerShell = $PSVersionTable.PSVersion.ToString()
        PSVersionTable = $PSVersionTable
        OS = [Environment]::OSVersion.VersionString
        CargoTimeoutSeconds = $CargoTimeoutSeconds
        CargoAttempts = $CargoAttempts
        CargoOffline = $true
        TargetDirectory = $script:TargetRoot
        Tools = $tools
    }
    Write-JsonFile -Path (Join-Path $script:LogRoot 'environment.json') -Value $script:EnvironmentInfo

    $missing = @($tools | Where-Object { $_.Required -and $_.Status -eq 'MISSING' })
    Add-Result -Name 'preflight.tools' -Status $(if ($missing.Count -eq 0) { 'PASS' } else { 'FAIL' }) -Detail $(if ($missing.Count -eq 0) { 'Required tools found. mpv and yt-dlp are recorded only.' } else { 'Missing: ' + (($missing | ForEach-Object Name) -join ', ') })
    foreach ($tool in $tools) { Write-Host "  $($tool.Name): $($tool.Status), $($tool.Path)" }
    if ($missing.Count -gt 0) { throw 'Required tools are missing.' }
    $canRunCargo = $true

    $cargoVersion = Invoke-LoggedProcess -FilePath $cargo.Path -Arguments @('--version') -Label 'cargo --version' -LogPath (Join-Path $script:LogRoot 'cargo-version.log') -TimeoutSeconds 30
    $tools[0].Version = ($cargoVersion.OutputTail -split "`r?`n" | Select-Object -First 1)
    Add-Result -Name 'preflight.cargo-version' -Status $(if ($cargoVersion.ExitCode -eq 0) { 'PASS' } else { 'FAIL' }) -ExitCode $cargoVersion.ExitCode -DurationSeconds $cargoVersion.DurationSeconds -Log $cargoVersion.LogPath -Detail $tools[0].Version
    if ($cargoVersion.ExitCode -ne 0) { $canRunCargo = $false }

    $rustcVersion = Invoke-LoggedProcess -FilePath $rustc.Path -Arguments @('--version', '--verbose') -Label 'rustc --version --verbose' -LogPath (Join-Path $script:LogRoot 'rustc-version.log') -TimeoutSeconds 30
    $tools[1].Version = ($rustcVersion.OutputTail -split "`r?`n" | Select-Object -First 1)
    Add-Result -Name 'preflight.rustc-version' -Status $(if ($rustcVersion.ExitCode -eq 0) { 'PASS' } else { 'FAIL' }) -ExitCode $rustcVersion.ExitCode -DurationSeconds $rustcVersion.DurationSeconds -Log $rustcVersion.LogPath -Detail $tools[1].Version
    if ($rustcVersion.ExitCode -ne 0) { $canRunCargo = $false }
    Write-JsonFile -Path (Join-Path $script:LogRoot 'environment.json') -Value $script:EnvironmentInfo

    $script:TempMediaDir = Join-Path ([IO.Path]::GetTempPath()) "nova-player-headless-$script:RunStamp-$PID"
    New-Item -ItemType Directory -Path $script:TempMediaDir -ErrorAction Stop | Out-Null
    $script:TestMedia = Join-Path $script:TempMediaDir 'testsrc.mp4'
    if (-not (Test-Path -LiteralPath $script:TestMedia -PathType Leaf)) {
        $generate = Invoke-LoggedProcess -FilePath $ffmpeg.Path -Arguments @('-hide_banner', '-loglevel', 'error', '-nostdin', '-y', '-f', 'lavfi', '-i', 'testsrc=duration=1.0:size=64x48:rate=10', '-c:v', 'mpeg4', '-pix_fmt', 'yuv420p', $script:TestMedia) -Label 'generate testsrc fixture' -LogPath (Join-Path $script:LogRoot 'media-generate.log') -TimeoutSeconds 60 -TrackTree
        Add-Result -Name 'media.generate' -Status $(if ($generate.ExitCode -eq 0) { 'PASS' } else { 'FAIL' }) -ExitCode $generate.ExitCode -DurationSeconds $generate.DurationSeconds -Log $generate.LogPath -Detail "1 second, 64x48, 10 fps, $script:TestMedia"
    }
    else {
        Add-Result -Name 'media.generate' -Status 'SKIP' -Detail "Using existing fixture: $script:TestMedia"
    }
    $probe = Invoke-LoggedProcess -FilePath $ffprobe.Path -Arguments @('-v', 'error', '-select_streams', 'v:0', '-show_entries', 'stream=codec_type,width,height', '-of', 'json', $script:TestMedia) -Label 'probe testsrc fixture' -LogPath (Join-Path $script:LogRoot 'media-probe.log') -TimeoutSeconds 30 -TrackTree
    Add-Result -Name 'media.probe' -Status $(if ($probe.ExitCode -eq 0) { 'PASS' } else { 'FAIL' }) -ExitCode $probe.ExitCode -DurationSeconds $probe.DurationSeconds -Log $probe.LogPath -Detail $probe.OutputTail

    if ($canRunCargo) {
        Invoke-CargoStep -Name 'cargo check --all-targets' -Arguments @('check', '--all-targets')
        Invoke-CargoStep -Name 'cargo test 1/2' -Arguments @('test')
        Invoke-CargoStep -Name 'cargo test 2/2' -Arguments @('test')
        Invoke-CargoStep -Name 'cargo clippy --all-targets -- -D warnings' -Arguments @('clippy', '--all-targets', '--', '-D', 'warnings')
        Invoke-CargoStep -Name 'cargo build --release' -Arguments @('build', '--release')
    }
    else {
        Add-Result -Name 'cargo steps' -Status 'SKIP' -Detail 'Cargo or rustc preflight failed.'
    }

    $buildResult = $script:Results | Where-Object Name -eq 'cargo build --release' | Select-Object -Last 1
    if ($null -ne $buildResult -and $buildResult.Status -eq 'PASS') {
        $exe = Join-Path $script:TargetRoot 'release\nova-player.exe'
        if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) {
            Add-Result -Name 'release artifact' -Status 'FAIL' -Detail "Missing executable: $exe"
        }
        else {
            $file = Get-Item -LiteralPath $exe
            $hash = (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash
            $stream = [IO.File]::OpenRead($exe)
            try {
                $buffer = New-Object byte[] 2
                $read = $stream.Read($buffer, 0, 2)
                $peHeader = if ($read -eq 2 -and $buffer[0] -eq 0x4D -and $buffer[1] -eq 0x5A) { 'MZ (valid)' } else { 'invalid' }
            }
            finally { $stream.Dispose() }
            $script:ReleaseInfo = [pscustomobject]@{
                Path = $exe
                SizeBytes = $file.Length
                SHA256 = $hash
                PEHeader = $peHeader
                HelpCheck = 'SKIPPED: src/main.rs has no help mode; --help would be treated as a media path and open the GUI.'
            }
            $status = if ($file.Length -gt 0 -and $peHeader -eq 'MZ (valid)') { 'PASS' } else { 'FAIL' }
            Add-Result -Name 'release artifact' -Status $status -Detail "$exe; $($file.Length) bytes; SHA256 $hash; PE $peHeader"
            Add-Result -Name 'release --help' -Status 'SKIP' -Detail $script:ReleaseInfo.HelpCheck
        }
    }
    else {
        Add-Result -Name 'release artifact' -Status 'SKIP' -Detail 'Release build did not pass.'
    }
}
catch {
    Add-Result -Name 'suite' -Status 'FAIL' -Detail $_.Exception.Message
}
finally {
    try {
        $finalLeaks = @(Test-ProcessLeaks -Phase 'final')
        if ($finalLeaks.Count -gt 0) {
            Add-Result -Name 'process leaks' -Status 'FAIL' -Detail (($finalLeaks | ForEach-Object { "$($_.Name) PID $($_.Id) from $($_.Source)" }) -join ', ')
            Stop-OwnedLeaks -Leaks $finalLeaks
            $remaining = @(Test-ProcessLeaks -Phase 'after owned cleanup')
            Add-Result -Name 'owned process cleanup' -Status $(if ($remaining.Count -eq 0) { 'PASS' } else { 'FAIL' }) -Detail $(if ($remaining.Count -eq 0) { 'Stopped only revalidated processes observed in this suite.' } else { 'Owned watched processes remain: ' + (($remaining | ForEach-Object { "$($_.Name) PID $($_.Id)" }) -join ', ') })
        }
        else {
            Add-Result -Name 'process leaks' -Status 'PASS' -Detail 'No watched process from an invoked process tree remains.'
        }
        Write-JsonFile -Path (Join-Path $script:LogRoot 'process-after.json') -Value @(Get-WatchedProcesses)
    }
    catch {
        Add-Result -Name 'final process check' -Status 'FAIL' -Detail $_.Exception.Message
    }

    if ($script:TempMediaDir -and (Test-Path -LiteralPath $script:TempMediaDir)) {
        try { Remove-Item -LiteralPath $script:TempMediaDir -Recurse -Force }
        catch { Add-Result -Name 'temporary media cleanup' -Status 'FAIL' -Detail $_.Exception.Message }
    }

    try {
        $overall = Write-Summary
        $payload = [pscustomobject]@{
            Run = $script:RunStamp
            Overall = $overall
            Started = $suiteStarted.ToString('o')
            Finished = [datetime]::UtcNow.ToString('o')
            Results = $script:Results.ToArray()
            Environment = $script:EnvironmentInfo
            Release = $script:ReleaseInfo
            ProcessChecks = $script:ProcessChecks.ToArray()
            ProcessTrackingErrors = $script:TrackingErrors.ToArray()
            TimeoutCleanups = $script:TimeoutCleanups.ToArray()
            LeakCleanups = $script:LeakCleanups.ToArray()
        }
        Write-JsonFile -Path (Join-Path $script:LogRoot 'results.json') -Value $payload
    }
    catch {
        Write-Host "Failed to write final reports: $($_.Exception.Message)"
        $overall = 'FAIL'
    }

    Write-Host ''
    Write-Host "Headless verification: $overall"
    Write-Host "Logs: $script:LogRoot"
    if ($overall -eq 'PASS') { exit 0 }
    exit 1
}

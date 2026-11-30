<#
.SYNOPSIS
  Checks the headless mpv JSON IPC playback contract against the Nova QA fixture.

.DESCRIPTION
  Requires ffprobe on PATH. The fixture must contain one video, two audio tracks
  with distinct language tags, two subtitle tracks, and four named chapters over
  at least 50 seconds. tools/make-test-media.ps1 generates a matching fixture.

  Live mode starts only the mpv.exe supplied with -Mpv, using the supplied or a
  generated unused named pipe. External subtitle auto-loading is disabled so mpv
  counts describe the fixture itself. It compares mpv metadata with ffprobe,
  switches tracks, seeks chapters, sets delay and A-B loop properties, accepts a
  frame step, and checks a clean exit. Cleanup kills only the process object started
  by this script. -SkipLive never starts mpv and does not require -Mpv or -Pipe.

.PARAMETER Fixture
  Path to the media fixture.

.PARAMETER Mpv
  Path or PATH command for mpv.exe. Required in live mode.

.PARAMETER Pipe
  Unused JSON IPC named pipe, for example \\.\pipe\nova-mpv-qa. A unique pipe is
  generated when this is omitted.

.PARAMETER SkipLive
  Validate the fixture with ffprobe only.

.PARAMETER TimeoutSeconds
  Timeout for process startup, each IPC request, ffprobe, and file loading.

.EXAMPLE
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/mpv-surface-check.ps1 `
    -Fixture C:\path\nova-mpv-fixture.mkv -SkipLive

.EXAMPLE
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/mpv-surface-check.ps1 `
    -Mpv C:\path\mpv.exe -Fixture C:\path\nova-mpv-fixture.mkv `
    -Pipe \\.\pipe\nova-mpv-qa
#>
[CmdletBinding()]
param(
    [string]$Fixture,
    [string]$Mpv,
    [string]$Pipe,
    [switch]$SkipLive,
    [ValidateRange(1, 120)]
    [int]$TimeoutSeconds = 10
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$script:TimeoutMs = $TimeoutSeconds * 1000
$script:MaxIpcLineChars = 1024 * 1024
$script:MaxProbeChars = 1024 * 1024
$script:Results = New-Object 'Collections.Generic.List[object]'
$script:PassCount = 0
$script:FailCount = 0
$script:NextRequestId = 0
$script:MpvProcess = $null
$script:IpcStream = $null
$script:IpcReader = $null
$script:IpcWriter = $null
$script:IpcPending = ''
$script:IpcReadTask = $null
$script:IpcReadBuffer = $null
$script:IpcWriteTask = $null
$script:IpcHealthy = $false
$script:Ready = $false
$script:FixturePath = $Fixture
$script:MpvPath = ''
$script:PipePath = ''

function Add-Check {
    param([string]$Name, [string]$Status, [string]$Detail)
    $script:Results.Add([pscustomobject]@{
        Name = $Name
        Status = $Status
        Detail = $Detail
    })
    if ($Status -eq 'PASS') { $script:PassCount += 1 }
    if ($Status -eq 'FAIL') { $script:FailCount += 1 }
}

function Invoke-Check {
    param([string]$Name, [scriptblock]$Body)
    try {
        $output = @(& $Body)
        $detail = if ($output.Count -eq 0) { 'ok' } else { $output -join '; ' }
        Add-Check -Name $Name -Status 'PASS' -Detail $detail
    }
    catch {
        Add-Check -Name $Name -Status 'FAIL' -Detail $_.Exception.Message
    }
}

function Invoke-MpvCheck {
    param([string]$Name, [scriptblock]$Body)
    if (-not $script:IpcHealthy) {
        Add-Check -Name $Name -Status 'FAIL' -Detail 'IPC unavailable after an earlier failure'
        return
    }
    Invoke-Check -Name $Name -Body $Body
}

function Assert-Equal {
    param([object]$Actual, [object]$Expected, [string]$Message)
    if ($Actual -cne $Expected) {
        throw "$Message (expected '$Expected', got '$Actual')"
    }
}

function Assert-Near {
    param([double]$Actual, [double]$Expected, [double]$Tolerance, [string]$Message)
    if ([double]::IsNaN($Actual) -or [double]::IsInfinity($Actual) -or [math]::Abs($Actual - $Expected) -gt $Tolerance) {
        throw "$Message (expected $Expected +/- $Tolerance, got $Actual)"
    }
}

function ConvertTo-WindowsArgument {
    param([string]$Value)
    $builder = New-Object Text.StringBuilder
    $slashes = 0
    foreach ($character in $Value.ToCharArray()) {
        if ($character -eq '\') {
            $slashes += 1
            continue
        }
        if ($character -eq '"') {
            [void]$builder.Append('\', $slashes * 2 + 1)
            [void]$builder.Append('"')
            $slashes = 0
            continue
        }
        if ($slashes -gt 0) { [void]$builder.Append('\', $slashes) }
        [void]$builder.Append($character)
        $slashes = 0
    }
    [void]$builder.Append('\', $slashes * 2)
    return '"' + $builder.ToString() + '"'
}

function Get-LanguageKey {
    param([object[]]$Items, [string]$Property)
    $languages = @($Items | ForEach-Object {
        $value = [string]$_.$Property
        if ([string]::IsNullOrWhiteSpace($value)) { '<missing>' } else { $value.ToLowerInvariant() }
    } | Sort-Object)
    return $languages -join ','
}

function Read-ProcessOutput {
    param([Diagnostics.Process]$Process, [datetime]$Deadline)
    $readers = @($Process.StandardOutput, $Process.StandardError)
    $buffers = @((New-Object 'char[]' 4096), (New-Object 'char[]' 4096))
    $builders = @((New-Object Text.StringBuilder), (New-Object Text.StringBuilder))
    $pending = @(
        [pscustomobject]@{ Index = 0; Reader = $readers[0]; Buffer = $buffers[0]; Builder = $builders[0]; Task = $readers[0].ReadAsync($buffers[0], 0, $buffers[0].Length) },
        [pscustomobject]@{ Index = 1; Reader = $readers[1]; Buffer = $buffers[1]; Builder = $builders[1]; Task = $readers[1].ReadAsync($buffers[1], 0, $buffers[1].Length) }
    )
    try {
        while ($pending.Count -gt 0) {
            $remaining = [int][math]::Floor(($Deadline - [datetime]::UtcNow).TotalMilliseconds)
            if ($remaining -le 0) { throw "ffprobe timed out after $TimeoutSeconds seconds" }
            $tasks = @($pending | ForEach-Object { $_.Task })
            $slot = [Threading.Tasks.Task]::WaitAny($tasks, $remaining)
            if ($slot -lt 0) { throw "ffprobe timed out after $TimeoutSeconds seconds" }
            $item = $pending[$slot]
            $count = $item.Task.GetAwaiter().GetResult()
            if ($count -eq 0) {
                $pending = @($pending | Where-Object { $_.Index -ne $item.Index })
                continue
            }
            if ($item.Builder.Length + $count -gt $script:MaxProbeChars) {
                throw "ffprobe output exceeded $script:MaxProbeChars characters"
            }
            [void]$item.Builder.Append($item.Buffer, 0, $count)
            $item.Task = $item.Reader.ReadAsync($item.Buffer, 0, $item.Buffer.Length)
        }
        return [pscustomobject]@{
            StdOut = $builders[0].ToString()
            StdErr = $builders[1].ToString()
        }
    }
    catch {
        if (-not $Process.HasExited) {
            $Process.Kill()
            $null = $Process.WaitForExit(2000)
        }
        foreach ($item in $pending) {
            if ($null -ne $item.Task) {
                try { $null = $item.Task.Wait(1000) } catch { }
            }
        }
        throw
    }
}

function Invoke-FFprobe {
    $ffprobe = Get-Command ffprobe -CommandType Application -ErrorAction Stop | Select-Object -First 1
    $startInfo = New-Object Diagnostics.ProcessStartInfo
    $startInfo.FileName = $ffprobe.Source
    $startInfo.Arguments = @(
        '-v', 'error', '-show_streams', '-show_chapters', '-show_format', '-of', 'json',
        (ConvertTo-WindowsArgument $script:FixturePath)
    ) -join ' '
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $process = New-Object Diagnostics.Process
    $process.StartInfo = $startInfo
    $null = $process.Start()
    try {
        $deadline = [datetime]::UtcNow.AddSeconds($TimeoutSeconds)
        $output = Read-ProcessOutput -Process $process -Deadline $deadline
        $remaining = [int][math]::Floor(($deadline - [datetime]::UtcNow).TotalMilliseconds)
        if ($remaining -le 0 -or -not $process.WaitForExit($remaining)) {
            throw "ffprobe timed out after $TimeoutSeconds seconds"
        }
        if ($process.ExitCode -ne 0) {
            $error = $output.StdErr.Trim()
            if ($error.Length -gt 500) { $error = $error.Substring(0, 500) }
            throw "ffprobe exited $($process.ExitCode): $error"
        }
        return $output.StdOut
    }
    finally {
        if (-not $process.HasExited) {
            $process.Kill()
            $null = $process.WaitForExit(2000)
        }
        $process.Dispose()
    }
}

function Read-Fixture {
    $json = Invoke-FFprobe
    $probe = $json | ConvertFrom-Json
    $streams = @($probe.streams)
    $video = @($streams | Where-Object { $_.codec_type -eq 'video' })
    $audio = @($streams | Where-Object { $_.codec_type -eq 'audio' })
    $subtitles = @($streams | Where-Object { $_.codec_type -eq 'subtitle' })
    $chapters = @($probe.chapters)
    $duration = [double]$probe.format.duration

    if ($video.Count -ne 1 -or $audio.Count -ne 2 -or $subtitles.Count -ne 2 -or $chapters.Count -ne 4) {
        throw "expected 1 video, 2 audio, 2 subtitles and 4 chapters; got $($video.Count) video, $($audio.Count) audio, $($subtitles.Count) subtitles and $($chapters.Count) chapters"
    }
    if ([double]::IsNaN($duration) -or $duration -lt 50.0) {
        throw "expected a fixture of at least 50 seconds; got $duration seconds"
    }

    $audioLanguages = @($audio | ForEach-Object { [string]$_.tags.language })
    if (@($audioLanguages | Where-Object { [string]::IsNullOrWhiteSpace($_) }).Count -gt 0) {
        throw 'both audio tracks must have language tags'
    }
    $languageKey = (@($audioLanguages | ForEach-Object { $_.ToLowerInvariant() } | Sort-Object) -join ',')
    $distinctLanguages = @($audioLanguages | ForEach-Object { $_.ToLowerInvariant() } | Select-Object -Unique)
    if ($distinctLanguages.Count -ne 2) {
        throw "expected two distinct audio languages; got '$languageKey'"
    }

    $chapterTimes = New-Object 'Collections.Generic.List[double]'
    $chapterNames = New-Object 'Collections.Generic.List[string]'
    $previousStart = -1.0
    foreach ($chapter in $chapters) {
        $name = [string]$chapter.tags.title
        $start = [double]$chapter.start_time
        $end = [double]$chapter.end_time
        if ([string]::IsNullOrWhiteSpace($name)) { throw 'every chapter must have a name' }
        if ([double]::IsNaN($start) -or [double]::IsNaN($end) -or $end -le $start) {
            throw "chapter '$name' has an invalid time range $start-$end"
        }
        if ($start -le $previousStart -or $start -ge $duration -or $end -gt $duration + 0.25) {
            throw "chapter '$name' has an unexpected time range $start-$end for duration $duration"
        }
        $chapterTimes.Add($start)
        $chapterNames.Add($name)
        $previousStart = $start
    }

    return [pscustomobject]@{
        Duration = $duration
        AudioCount = $audio.Count
        AudioLanguageKey = $languageKey
        SubtitleCount = $subtitles.Count
        ChapterTimes = $chapterTimes.ToArray()
        ChapterNames = $chapterNames.ToArray()
    }
}

function Start-Mpv {
    $startInfo = New-Object Diagnostics.ProcessStartInfo
    $startInfo.FileName = $script:MpvPath
    $startInfo.Arguments = @(
        '--no-config', '--terminal=no', '--sub-auto=no',
        (ConvertTo-WindowsArgument "--input-ipc-server=$script:PipePath"),
        '--idle=yes', '--vo=null', '--ao=null', '--',
        (ConvertTo-WindowsArgument $script:FixturePath)
    ) -join ' '
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardInput = $true
    $process = New-Object Diagnostics.Process
    $process.StartInfo = $startInfo
    $null = $process.Start()
    $script:MpvProcess = $process
    $process.StandardInput.Close()
}

function Assert-IpcPipe {
    if (-not $script:PipePath.StartsWith('\\.\pipe\', [StringComparison]::OrdinalIgnoreCase)) {
        throw '-Pipe must be a named pipe such as \\.\pipe\nova-mpv-qa'
    }
    $pipeName = $script:PipePath.Substring('\\.\pipe\'.Length)
    if ([string]::IsNullOrWhiteSpace($pipeName) -or $pipeName.Length -gt 256 -or $pipeName.IndexOfAny([char[]]@('/', '\', [char]0)) -ge 0 -or $pipeName -match '[\x00-\x1F]') {
        throw '-Pipe contains an invalid named-pipe name'
    }
}

function Assert-PipeUnused {
    $matches = [IO.Directory]::GetFiles('\\.\pipe\', $script:PipePath.Substring('\\.\pipe\'.Length))
    if (@($matches | Where-Object { $_ -ieq $script:PipePath }).Count -gt 0) {
        throw "-Pipe is already in use: $script:PipePath"
    }
}

function Connect-MpvIpc {
    Assert-IpcPipe
    $pipeName = $script:PipePath.Substring('\\.\pipe\'.Length)
    $stream = New-Object IO.Pipes.NamedPipeClientStream('.', $pipeName, ([IO.Pipes.PipeDirection]::InOut), ([IO.Pipes.PipeOptions]::Asynchronous))
    try {
        $stream.Connect($script:TimeoutMs)
    }
    catch {
        $stream.Dispose()
        throw
    }
    $utf8 = New-Object Text.UTF8Encoding($false)
    $script:IpcStream = $stream
    $script:IpcReader = New-Object IO.StreamReader($stream, $utf8, 4096, $true)
    $script:IpcWriter = New-Object IO.StreamWriter($stream, $utf8, 4096, $true)
    $script:IpcWriter.NewLine = "`n"
    $script:IpcWriter.AutoFlush = $false
    $script:IpcPending = ''
    $script:IpcReadTask = $null
    $script:IpcReadBuffer = $null
    $script:IpcWriteTask = $null
    $script:IpcHealthy = $true
}

function Read-IpcLine {
    $deadline = [datetime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ($true) {
        $newline = $script:IpcPending.IndexOf("`n")
        if ($newline -ge 0) {
            $line = $script:IpcPending.Substring(0, $newline).TrimEnd("`r")
            $script:IpcPending = $script:IpcPending.Substring($newline + 1)
            if ($line.Length -gt $script:MaxIpcLineChars) {
                throw "IPC line exceeded $script:MaxIpcLineChars characters"
            }
            return $line
        }
        if ($script:IpcPending.Length -gt $script:MaxIpcLineChars) {
            throw "IPC line exceeded $script:MaxIpcLineChars characters"
        }
        $remaining = [int][math]::Floor(($Deadline - [datetime]::UtcNow).TotalMilliseconds)
        if ($remaining -le 0) { throw "IPC read timed out after $TimeoutSeconds seconds" }
        if ($null -eq $script:IpcReadTask) {
            $script:IpcReadBuffer = New-Object 'char[]' 4096
            $wanted = [math]::Min($script:IpcReadBuffer.Length, $script:MaxIpcLineChars + 1 - $script:IpcPending.Length)
            $script:IpcReadTask = $script:IpcReader.ReadAsync($script:IpcReadBuffer, 0, $wanted)
        }
        try {
            if (-not $script:IpcReadTask.Wait($remaining)) {
                throw "IPC read timed out after $TimeoutSeconds seconds"
            }
            $count = $script:IpcReadTask.GetAwaiter().GetResult()
        }
        catch {
            throw "IPC read failed or timed out: $($_.Exception.Message)"
        }
        $buffer = $script:IpcReadBuffer
        $script:IpcReadTask = $null
        $script:IpcReadBuffer = $null
        if ($count -eq 0) { throw 'mpv closed the IPC pipe' }
        $script:IpcPending += [string]::new($buffer, 0, $count)
    }
}

function Write-IpcLine {
    param([string]$Json)
    $script:IpcWriteTask = $script:IpcWriter.WriteAsync($Json + "`n")
    if (-not $script:IpcWriteTask.Wait($script:TimeoutMs)) {
        $script:IpcHealthy = $false
        throw "IPC write timed out after $TimeoutSeconds seconds"
    }
    $null = $script:IpcWriteTask.GetAwaiter().GetResult()
    $script:IpcWriteTask = $null
    $script:IpcWriteTask = $script:IpcWriter.FlushAsync()
    if (-not $script:IpcWriteTask.Wait($script:TimeoutMs)) {
        $script:IpcHealthy = $false
        throw "IPC flush timed out after $TimeoutSeconds seconds"
    }
    $null = $script:IpcWriteTask.GetAwaiter().GetResult()
    $script:IpcWriteTask = $null
}

function Send-MpvCommand {
    param([Parameter(Mandatory = $true)][object[]]$Command)
    $script:NextRequestId += 1
    $requestId = $script:NextRequestId
    $label = [string]$Command[0]
    if ($Command.Count -gt 1) { $label += ' ' + [string]$Command[1] }
    $request = [ordered]@{ command = $Command; request_id = $requestId }
    $json = $request | ConvertTo-Json -Depth 10 -Compress
    try {
        Write-IpcLine -Json $json
    }
    catch {
        $script:IpcHealthy = $false
        throw "IPC write failed for $label`: $($_.Exception.Message)"
    }

    $deadline = [datetime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ([datetime]::UtcNow -lt $deadline) {
        try {
            $line = Read-IpcLine
            $message = $line | ConvertFrom-Json
        }
        catch {
            $script:IpcHealthy = $false
            throw "IPC response failed for $label`: $($_.Exception.Message)"
        }
        if ($null -eq $message.request_id -or [long]$message.request_id -ne $requestId) { continue }
        if ($null -ne $message.error -and [string]$message.error -ne 'success') {
            $error = $message.error | ConvertTo-Json -Depth 5 -Compress
            throw "mpv rejected $label`: $error"
        }
        return $message.data
    }
    $script:IpcHealthy = $false
    throw "IPC response timed out for $label after $TimeoutSeconds seconds"
}

function Wait-MpvReady {
    $deadline = [datetime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ([datetime]::UtcNow -lt $deadline) {
        if ($script:MpvProcess.HasExited) {
            throw "mpv exited before loading the fixture (exit code $($script:MpvProcess.ExitCode))"
        }
        try {
            $tracks = @(Send-MpvCommand -Command @('get_property', 'track-list'))
            $audioCount = @($tracks | Where-Object { $_.type -eq 'audio' }).Count
            if ($audioCount -gt 0) {
                $duration = Send-MpvCommand -Command @('get_property', 'duration')
                if ($null -ne $duration -and [double]$duration -gt 0) { return [double]$duration }
            }
        }
        catch {
            if (-not $script:IpcHealthy) { throw }
        }
        Start-Sleep -Milliseconds 50
    }
    throw "mpv did not load the fixture within $TimeoutSeconds seconds"
}

function Wait-MpvPosition {
    param([double]$Expected, [double]$Tolerance)
    $deadline = [datetime]::UtcNow.AddSeconds($TimeoutSeconds)
    $actual = [double]::NaN
    while ([datetime]::UtcNow -lt $deadline) {
        if ($script:MpvProcess.HasExited) { throw 'mpv exited during a chapter seek' }
        $actual = [double](Send-MpvCommand -Command @('get_property', 'time-pos'))
        if (-not [double]::IsNaN($actual) -and -not [double]::IsInfinity($actual) -and [math]::Abs($actual - $Expected) -le $Tolerance) {
            return $actual
        }
        Start-Sleep -Milliseconds 25
    }
    throw "time-pos did not reach $Expected within $TimeoutSeconds seconds (last value $actual)"
}

function Stop-OwnedMpv {
    $process = $script:MpvProcess
    if ($null -eq $process) { throw 'no owned mpv process was started' }
    if ($process.HasExited) {
        if ($process.ExitCode -ne 0) { throw "owned mpv exited with code $($process.ExitCode)" }
        return "PID=$($process.Id); already exited with code 0"
    }

    $ownedId = $process.Id
    if ($null -ne $script:IpcWriter -and $script:IpcHealthy) {
        $quit = [ordered]@{ command = @('quit') } | ConvertTo-Json -Depth 5 -Compress
        try {
            Write-IpcLine -Json $quit
        }
        catch {
            if (-not $process.HasExited) { throw "IPC quit failed for owned PID ${ownedId}: $($_.Exception.Message)" }
        }
    }

    if (-not $process.WaitForExit(3000)) {
        $process.Kill()
        $null = $process.WaitForExit(2000)
        throw "owned mpv PID $ownedId did not quit within 3 seconds and was killed"
    }
    if ($process.ExitCode -ne 0) { throw "owned mpv PID $ownedId exited with code $($process.ExitCode)" }
    return "PID=$ownedId; exit=0"
}

function Close-Ipc {
    if ($null -ne $script:IpcStream) {
        try { $script:IpcStream.Dispose() } catch { }
    }
    foreach ($task in @($script:IpcReadTask, $script:IpcWriteTask)) {
        if ($null -ne $task) {
            try { $null = $task.Wait(1000) } catch { }
        }
    }
    foreach ($item in @($script:IpcWriter, $script:IpcReader)) {
        if ($null -ne $item) {
            try { $item.Dispose() } catch { }
        }
    }
    $script:IpcWriter = $null
    $script:IpcReader = $null
    $script:IpcStream = $null
    $script:IpcReadTask = $null
    $script:IpcReadBuffer = $null
    $script:IpcWriteTask = $null
    $script:IpcHealthy = $false
}

$fixtureInfo = $null
try {
    if ([string]::IsNullOrWhiteSpace($Fixture)) { throw '-Fixture is required' }
    $script:FixturePath = [IO.Path]::GetFullPath($Fixture)
    if (-not (Test-Path -LiteralPath $script:FixturePath -PathType Leaf)) {
        throw "fixture not found: $script:FixturePath"
    }
    $fixtureInfo = Read-Fixture
    $chapterSummary = $fixtureInfo.ChapterNames -join '|'
    Add-Check -Name 'fixture' -Status 'PASS' -Detail "duration=$([math]::Round($fixtureInfo.Duration, 3))s; audio=$($fixtureInfo.AudioCount) [$($fixtureInfo.AudioLanguageKey)]; subtitles=$($fixtureInfo.SubtitleCount); chapters=$($fixtureInfo.ChapterNames.Count) [$chapterSummary]"
}
catch {
    Add-Check -Name 'fixture' -Status 'FAIL' -Detail $_.Exception.Message
}

if ($null -ne $fixtureInfo) {
    if (-not $SkipLive) {
        try {
            if ([string]::IsNullOrWhiteSpace($Mpv)) { throw '-Mpv is required in live mode' }
            $mpvCommand = Get-Command -Name $Mpv -CommandType Application -ErrorAction Stop | Select-Object -First 1
            $script:MpvPath = $mpvCommand.Source
            if ([string]::IsNullOrWhiteSpace($Pipe)) {
                $Pipe = '\\.\pipe\nova-mpv-qa-' + $PID + '-' + [Guid]::NewGuid().ToString('N')
            }
            $script:PipePath = $Pipe
            Assert-IpcPipe
            Assert-PipeUnused
            Start-Mpv
            Connect-MpvIpc
        }
        catch {
            Add-Check -Name 'startup' -Status 'FAIL' -Detail $_.Exception.Message
        }

        if ($script:IpcHealthy) {
            Invoke-MpvCheck -Name 'mpv ready' -Body {
                $duration = Wait-MpvReady
                $null = Send-MpvCommand -Command @('set_property', 'pause', $true)
                $paused = Send-MpvCommand -Command @('get_property', 'pause')
                Assert-Equal -Actual $paused -Expected $true -Message 'pause property'
                $script:Ready = $true
                "PID=$($script:MpvProcess.Id); duration=$([math]::Round($duration, 3))s; paused=true"
            }
        }

        if ($script:Ready) {
            Invoke-MpvCheck -Name 'audio tracks' -Body {
                $tracks = @(Send-MpvCommand -Command @('get_property', 'track-list'))
                $audio = @($tracks | Where-Object { $_.type -eq 'audio' })
                Assert-Equal -Actual $audio.Count -Expected $fixtureInfo.AudioCount -Message 'mpv audio track count'
                $languages = Get-LanguageKey -Items $audio -Property 'lang'
                Assert-Equal -Actual $languages -Expected $fixtureInfo.AudioLanguageKey -Message 'mpv audio languages'
                "count=$($audio.Count); languages=$languages"
            }

            Invoke-MpvCheck -Name 'audio switching' -Body {
                $tracks = @(Send-MpvCommand -Command @('get_property', 'track-list') | Where-Object { $_.type -eq 'audio' } | Sort-Object id)
                $ids = @($tracks | ForEach-Object { [int]$_.id })
                if ($ids.Count -lt 2) { throw 'fewer than two audio tracks are selectable' }
                $null = Send-MpvCommand -Command @('set_property', 'aid', $ids[1])
                Assert-Equal -Actual ([int](Send-MpvCommand -Command @('get_property', 'aid'))) -Expected $ids[1] -Message 'second audio track selection'
                $null = Send-MpvCommand -Command @('set_property', 'aid', $ids[0])
                Assert-Equal -Actual ([int](Send-MpvCommand -Command @('get_property', 'aid'))) -Expected $ids[0] -Message 'first audio track selection'
                "aid $($ids[0])->$($ids[1])->$($ids[0])"
            }

            Invoke-MpvCheck -Name 'subtitle tracks' -Body {
                $tracks = @(Send-MpvCommand -Command @('get_property', 'track-list'))
                $subtitles = @($tracks | Where-Object { $_.type -eq 'sub' })
                Assert-Equal -Actual $subtitles.Count -Expected $fixtureInfo.SubtitleCount -Message 'mpv subtitle track count'
                $languages = Get-LanguageKey -Items $subtitles -Property 'lang'
                "count=$($subtitles.Count); languages=$languages"
            }

            Invoke-MpvCheck -Name 'subtitle switching' -Body {
                $tracks = @(Send-MpvCommand -Command @('get_property', 'track-list') | Where-Object { $_.type -eq 'sub' } | Sort-Object id)
                $ids = @($tracks | ForEach-Object { [int]$_.id })
                if ($ids.Count -lt 2) { throw 'fewer than two subtitle tracks are selectable' }
                $null = Send-MpvCommand -Command @('set_property', 'sid', $ids[1])
                Assert-Equal -Actual ([int](Send-MpvCommand -Command @('get_property', 'sid'))) -Expected $ids[1] -Message 'second subtitle track selection'
                $null = Send-MpvCommand -Command @('set_property', 'sid', $ids[0])
                Assert-Equal -Actual ([int](Send-MpvCommand -Command @('get_property', 'sid'))) -Expected $ids[0] -Message 'first subtitle track selection'
                "sid $($ids[0])->$($ids[1])->$($ids[0])"
            }

            Invoke-MpvCheck -Name 'chapters' -Body {
                $chapters = @(Send-MpvCommand -Command @('get_property', 'chapter-list'))
                Assert-Equal -Actual $chapters.Count -Expected $fixtureInfo.ChapterNames.Count -Message 'mpv chapter count'
                for ($index = 0; $index -lt $chapters.Count; $index++) {
                    Assert-Equal -Actual ([string]$chapters[$index].title) -Expected $fixtureInfo.ChapterNames[$index] -Message "mpv chapter $($index + 1) name"
                    Assert-Near -Actual ([double]$chapters[$index].time) -Expected $fixtureInfo.ChapterTimes[$index] -Tolerance 0.05 -Message "mpv chapter $($index + 1) time"
                }
                $names = @($chapters | ForEach-Object { [string]$_.title }) -join '|'
                "count=$($chapters.Count); names=$names"
            }

            Invoke-MpvCheck -Name 'chapter seeks' -Body {
                $maxError = 0.0
                for ($index = 0; $index -lt $fixtureInfo.ChapterTimes.Count; $index++) {
                    $expected = $fixtureInfo.ChapterTimes[$index]
                    $null = Send-MpvCommand -Command @('seek', $expected, 'absolute', 'exact')
                    $actual = Wait-MpvPosition -Expected $expected -Tolerance 0.25
                    $error = [math]::Abs($actual - $expected)
                    if ($error -gt $maxError) { $maxError = $error }
                    Assert-Near -Actual $actual -Expected $expected -Tolerance 0.25 -Message "seek to chapter $($index + 1)"
                }
                "$($fixtureInfo.ChapterTimes.Count)/$($fixtureInfo.ChapterTimes.Count) seeks; max error=$([math]::Round($maxError, 3))s"
            }

            Invoke-MpvCheck -Name 'subtitle delay' -Body {
                $null = Send-MpvCommand -Command @('set_property', 'sub-delay', 0.125)
                Assert-Near -Actual ([double](Send-MpvCommand -Command @('get_property', 'sub-delay'))) -Expected 0.125 -Tolerance 0.0001 -Message 'sub-delay value'
                $null = Send-MpvCommand -Command @('set_property', 'sub-delay', 0.0)
                Assert-Near -Actual ([double](Send-MpvCommand -Command @('get_property', 'sub-delay'))) -Expected 0.0 -Tolerance 0.0001 -Message 'sub-delay reset'
                'set 0.125s; reset 0s'
            }

            Invoke-MpvCheck -Name 'audio delay' -Body {
                $null = Send-MpvCommand -Command @('set_property', 'audio-delay', -0.25)
                Assert-Near -Actual ([double](Send-MpvCommand -Command @('get_property', 'audio-delay'))) -Expected -0.25 -Tolerance 0.0001 -Message 'audio-delay value'
                $null = Send-MpvCommand -Command @('set_property', 'audio-delay', 0.0)
                Assert-Near -Actual ([double](Send-MpvCommand -Command @('get_property', 'audio-delay'))) -Expected 0.0 -Tolerance 0.0001 -Message 'audio-delay reset'
                'set -0.250s; reset 0s'
            }

            Invoke-MpvCheck -Name 'A-B loop' -Body {
                $null = Send-MpvCommand -Command @('set_property', 'ab-loop-a', 5.0)
                $null = Send-MpvCommand -Command @('set_property', 'ab-loop-b', 6.0)
                $null = Send-MpvCommand -Command @('set_property', 'ab-loop-count', 2)
                Assert-Near -Actual ([double](Send-MpvCommand -Command @('get_property', 'ab-loop-a'))) -Expected 5.0 -Tolerance 0.0001 -Message 'ab-loop-a value'
                Assert-Near -Actual ([double](Send-MpvCommand -Command @('get_property', 'ab-loop-b'))) -Expected 6.0 -Tolerance 0.0001 -Message 'ab-loop-b value'
                Assert-Equal -Actual ([int](Send-MpvCommand -Command @('get_property', 'ab-loop-count'))) -Expected 2 -Message 'ab-loop-count value'
                $null = Send-MpvCommand -Command @('set_property', 'ab-loop-a', 'no')
                $null = Send-MpvCommand -Command @('set_property', 'ab-loop-b', 'no')
                $null = Send-MpvCommand -Command @('set_property', 'ab-loop-count', 'inf')
                Assert-Equal -Actual ([string](Send-MpvCommand -Command @('get_property', 'ab-loop-count'))) -Expected 'inf' -Message 'ab-loop-count reset'
                'a=5.000s; b=6.000s; count=2; reset accepted'
            }

            Invoke-MpvCheck -Name 'frame-step' -Body {
                $null = Send-MpvCommand -Command @('frame-step')
                Assert-Equal -Actual (Send-MpvCommand -Command @('get_property', 'pause')) -Expected $true -Message 'pause after frame-step'
                'command accepted; paused=true'
            }
        }

        if ($null -ne $script:MpvProcess) {
            Invoke-Check -Name 'clean shutdown' -Body { Stop-OwnedMpv }
        }
    }
}

$forcedCleanup = $false
try {
    if ($null -ne $script:MpvProcess) {
        if (-not $script:MpvProcess.HasExited) {
            $ownedId = $script:MpvProcess.Id
            $script:MpvProcess.Kill()
            $exited = $script:MpvProcess.WaitForExit(2000)
            $forcedCleanup = $true
            Add-Check -Name 'cleanup' -Status 'FAIL' -Detail "killed owned mpv PID $ownedId; exited=$exited"
        }
        $script:MpvProcess.Dispose()
        $script:MpvProcess = $null
    }
}
catch {
    $forcedCleanup = $true
    Add-Check -Name 'cleanup' -Status 'FAIL' -Detail $_.Exception.Message
}
finally {
    Close-Ipc
}

if ($SkipLive) { $mode = 'skip-live' } else { $mode = 'live' }
$status = if ($script:FailCount -eq 0) { 'PASS' } else { 'FAIL' }
Write-Host "mpv surface QA: $status"
Write-Host "mode=$mode"
Write-Host "fixture=$script:FixturePath"
Write-Host "mpv=$(if ($SkipLive) { 'not launched' } else { $script:MpvPath })"
Write-Host "pipe=$(if ($SkipLive) { 'not used' } else { $script:PipePath })"
foreach ($result in $script:Results) {
    $detail = ([string]$result.Detail) -replace '\s+', ' '
    if ($detail.Length -gt 500) { $detail = $detail.Substring(0, 500) + '...' }
    Write-Host ("[{0}] {1}: {2}" -f $result.Status, $result.Name, $detail)
}
Write-Host "summary: $script:PassCount passed, $script:FailCount failed"
if ($script:FailCount -gt 0 -or $forcedCleanup) { exit 1 }
exit 0

<#
.SYNOPSIS
  Measure a Nova GPU target (render_probe, gpu_player, mpv, ...) for N seconds.

.DESCRIPTION
  Launches the target process while background jobs sample CPU/RSS across the
  launched PID's process tree and GPU memory/utilization. Separately captures
  target stdout and stderr, enforces a bounded run duration, and parses the
  target's own in-process frame timings from stdout. No admin rights, no
  PresentMon, no ETW, no display-mode/refresh changes.

.EXAMPLE
  & .\tools\gpu-profile\profile.ps1 -Target .\target\release\render_probe.exe `
    -Arguments @('--seconds','10') -ProcessName render_probe -Label render-probe
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Target,
    [string[]]$Arguments = @(),
    [string]$ProcessName = '',
    [string]$Label = 'run',
    [double]$Seconds = 10,
    [int]$SampleMs = 250,
    [int]$GpuSampleMs = 3000,
    [double]$WarmupSec = 1.0,
    [string]$OutDir = (Join-Path $PSScriptRoot 'results'),
    [switch]$SelfTest
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Parse-TargetLines {
    param([string]$Path)
    $fields = [ordered]@{}
    $mpvFps = [System.Collections.Generic.List[double]]::new()
    $mpvDropped = [System.Collections.Generic.List[double]]::new()
    if (Test-Path -LiteralPath $Path) {
        foreach ($line in Get-Content -LiteralPath $Path) {
            if ($line -match '^\s*([A-Za-z][^:]{1,70}):\s*(.+?)\s*$') {
                $fields[$matches[1].Trim()] = $matches[2].Trim()
            } elseif ($line -match '^\s*([A-Za-z][A-Za-z0-9 _/>\-]{1,40}?)\s{2,}(.+?)\s*$') {
                $fields[$matches[1].Trim()] = $matches[2].Trim()
            }
            if ($line -match 'fps=\s*([0-9]+(?:\.[0-9]+)?)') { $mpvFps.Add([double]$matches[1]) }
            if ($line -match 'dropped=\s*([0-9]+)') { $mpvDropped.Add([double]$matches[1]) }
        }
    }
    return [pscustomobject]@{ Fields = $fields; MpvFps = $mpvFps; MpvDropped = $mpvDropped }
}

function Aggregate-CpuByProcess {
    param([object[]]$Samples)
    $cpuByPid = @{}
    foreach ($sample in $Samples) {
        if ($null -eq $sample -or -not $sample.PSObject.Properties['cpu_by_process_s']) { continue }
        $map = $sample.cpu_by_process_s
        if ($null -eq $map) { continue }
        if ($map -is [System.Collections.IDictionary]) {
            foreach ($k in $map.Keys) {
                if (-not $cpuByPid.ContainsKey($k)) { $cpuByPid[$k] = 0.0 }
                $cpuByPid[$k] += [double]$map[$k]
            }
        } else {
            foreach ($prop in $map.PSObject.Properties) {
                $k = [string]$prop.Name
                if (-not $cpuByPid.ContainsKey($k)) { $cpuByPid[$k] = 0.0 }
                $cpuByPid[$k] += [double]$prop.Value
            }
        }
    }
    $byProcess = @()
    foreach ($key in ($cpuByPid.Keys | Sort-Object)) {
        $byProcess += [pscustomobject]@{ process = $key; cpu_seconds_steady = [math]::Round($cpuByPid[$key], 3) }
    }
    return ,$byProcess
}

function Mean {
    param([double[]]$Values)
    if (-not $Values -or $Values.Count -eq 0) { return 0.0 }
    $sum = 0.0
    foreach ($value in $Values) { $sum += $value }
    return $sum / $Values.Count
}

function Peak {
    param([double[]]$Values)
    if (-not $Values -or $Values.Count -eq 0) { return 0.0 }
    return [double]($Values | Measure-Object -Maximum).Maximum
}

function Format-Line {
    param([string]$Key, [string]$Value)
    '{0,-38} {1}' -f $Key, $Value
}

if ($SelfTest) {
    $tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("nova-gpu-profile-selftest-{0}-{1}.out" -f (Get-Date -Format 'yyyyMMddHHmmssfff'), $PID)
    try {
        @(
            'adapter                      NVIDIA GeForce RTX 4060',
            'upload p50/p99/max           0.697 ms / 5.934 ms / 9.100 ms',
            'presented: 240 frames, 24.00 fps',
            'STATUS fps=24.0 dropped=0'
        ) | Set-Content -LiteralPath $tmp -Encoding UTF8
        $parsedTest = Parse-TargetLines -Path $tmp
        if ($parsedTest.Fields['adapter'] -ne 'NVIDIA GeForce RTX 4060') { throw 'SelfTest failed: adapter parse' }
        if ($parsedTest.Fields['presented'] -ne '240 frames, 24.00 fps') { throw 'SelfTest failed: colon field parse' }
        if ($parsedTest.MpvFps.Count -ne 1 -or $parsedTest.MpvFps[0] -ne 24.0) { throw 'SelfTest failed: mpv fps parse' }
        if ($parsedTest.MpvDropped.Count -ne 1 -or $parsedTest.MpvDropped[0] -ne 0.0) { throw 'SelfTest failed: mpv dropped parse' }

        $jsonSample = '{"cpu_by_process_s":{"gpu_player#100":0.25,"helper#101":0.125}}' | ConvertFrom-Json
        $agg = Aggregate-CpuByProcess -Samples @($jsonSample, $jsonSample)
        if ($agg.Count -ne 2) { throw "SelfTest failed: expected 2 aggregated processes, got $($agg.Count)" }
        if ($agg[0].process -ne 'gpu_player#100' -or $agg[0].cpu_seconds_steady -ne 0.5) { throw 'SelfTest failed: cpu_by_process_s PSCustomObject aggregation' }
        Write-Output 'profile.ps1 self-test passed.'
        exit 0
    } finally {
        Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
    }
}

if ($Seconds -le 0) { throw "Seconds must be > 0 (got $Seconds)" }
if ($SampleMs -lt 20) { throw "SampleMs must be >= 20 (got $SampleMs)" }
if ($GpuSampleMs -lt 250) { throw "GpuSampleMs must be >= 250 (got $GpuSampleMs)" }

function Stop-TargetProcessTree {
    param([int]$RootPid)
    $pids = New-Object 'System.Collections.Generic.List[int]'
    try {
        $all = @(Get-CimInstance Win32_Process -ErrorAction Stop | Select-Object ProcessId,ParentProcessId)
        $seen = New-Object 'System.Collections.Generic.HashSet[int]'
        $queue = New-Object 'System.Collections.Generic.Queue[int]'
        $queue.Enqueue($RootPid)
        while ($queue.Count -gt 0) {
            $cur = $queue.Dequeue()
            if ($seen.Add($cur)) {
                $pids.Add($cur)
                foreach ($ch in $all | Where-Object { $_.ParentProcessId -eq $cur }) {
                    $queue.Enqueue([int]$ch.ProcessId)
                }
            }
        }
    } catch {
        $pids.Add($RootPid)
    }
    for ($i = $pids.Count - 1; $i -ge 0; $i--) {
        try { Stop-Process -Id $pids[$i] -Force -ErrorAction SilentlyContinue } catch {}
    }
}

$samplerBlock = {
    param([int]$RootPid, [int]$SampleMs, [double]$MaxSamplerSec, [string]$StopFile, [string]$SamplesPath)
    $ErrorActionPreference = 'SilentlyContinue'
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $known = @{}
    $previous = @{}
    $prevAt = 0.0

    while (-not (Test-Path -LiteralPath $StopFile) -and $sw.Elapsed.TotalSeconds -lt $MaxSamplerSec) {
        Start-Sleep -Milliseconds $SampleMs
        if (Test-Path -LiteralPath $StopFile) { break }

        # Refresh descendants from Win32_Process on every tick so newly spawned children are tracked.
        $activeIds = [System.Collections.Generic.HashSet[int]]::new()
        try {
            $all = @(Get-CimInstance Win32_Process -ErrorAction Stop | Select-Object ProcessId,ParentProcessId,Name)
            $byParent = @{}
            $byId = @{}
            foreach ($row in $all) {
                $pidInt = [int]$row.ProcessId
                $parentInt = [int]$row.ParentProcessId
                $byId[$pidInt] = [string]$row.Name
                if (-not $byParent.ContainsKey($parentInt)) {
                    $byParent[$parentInt] = [System.Collections.Generic.List[int]]::new()
                }
                $byParent[$parentInt].Add($pidInt)
            }
            if ($byId.ContainsKey($RootPid)) {
                $queue = [System.Collections.Generic.Queue[int]]::new()
                $queue.Enqueue($RootPid)
                while ($queue.Count -gt 0) {
                    $id = $queue.Dequeue()
                    if (-not $activeIds.Add($id)) { continue }
                    if (-not $known.ContainsKey($id)) {
                        $rawName = $byId[$id]
                        $known[$id] = [System.IO.Path]::GetFileNameWithoutExtension($rawName)
                    }
                    if ($byParent.ContainsKey($id)) {
                        foreach ($childId in $byParent[$id]) { $queue.Enqueue($childId) }
                    }
                }
            }
        } catch {
            try {
                $rp = [System.Diagnostics.Process]::GetProcessById($RootPid)
                if ($rp -and -not $rp.HasExited) {
                    [void]$activeIds.Add($RootPid)
                    if (-not $known.ContainsKey($RootPid)) { $known[$RootPid] = [string]$rp.ProcessName }
                }
            } catch {}
        }

        if ($activeIds.Count -eq 0) { continue }

        $elapsed = $sw.Elapsed.TotalSeconds
        $deltaWall = [Math]::Max(0.001, $elapsed - $prevAt)
        $prevAt = $elapsed
        $cpuSeconds = 0.0
        $kernelSeconds = 0.0
        $userSeconds = 0.0
        $rssBytes = 0.0
        $privateBytes = 0.0
        $perProcess = [ordered]@{}

        foreach ($id in $activeIds) {
            try {
                $p = [System.Diagnostics.Process]::GetProcessById($id)
                $procLabel = if ($known.ContainsKey($id) -and $known[$id]) { $known[$id] } else { [string]$p.ProcessName }
                $known[$id] = $procLabel
                $current = [pscustomobject]@{
                    Cpu     = $p.TotalProcessorTime.TotalSeconds
                    Kernel  = $p.PrivilegedProcessorTime.TotalSeconds
                    User    = $p.UserProcessorTime.TotalSeconds
                    Rss     = [double]$p.WorkingSet64
                    Private = [double]$p.PrivateMemorySize64
                }
                $delta = 0.0
                $kd = 0.0
                $ud = 0.0
                if ($previous.ContainsKey($id)) {
                    $delta = [Math]::Max(0.0, $current.Cpu - $previous[$id].Cpu)
                    $kd = [Math]::Max(0.0, $current.Kernel - $previous[$id].Kernel)
                    $ud = [Math]::Max(0.0, $current.User - $previous[$id].User)
                }
                $previous[$id] = $current
                $cpuSeconds += $delta
                $kernelSeconds += $kd
                $userSeconds += $ud
                $rssBytes += $current.Rss
                $privateBytes += $current.Private
                $perProcess["$procLabel#$id"] = [math]::Round($delta, 6)
            } catch {}
        }

        $sample = [pscustomobject][ordered]@{
            t_s                 = [math]::Round($elapsed, 3)
            cpu_pct_all_cores   = 0.0
            cpu_seconds         = [math]::Round($cpuSeconds, 6)
            cpu_kernel_seconds  = [math]::Round($kernelSeconds, 6)
            cpu_user_seconds    = [math]::Round($userSeconds, 6)
            rss_mb              = [math]::Round($rssBytes / 1MB, 2)
            private_mb          = [math]::Round($privateBytes / 1MB, 2)
            cpu_by_process_s    = $perProcess
            process_tree        = @($known.Keys | Sort-Object | ForEach-Object { "$($known[$_])#$_" })
            wall_delta_s        = [math]::Round($deltaWall, 3)
        }
        Add-Content -LiteralPath $SamplesPath -Value ($sample | ConvertTo-Json -Compress -Depth 6)
    }
}

$gpuSamplerBlock = {
    param([int]$RootPid, [int]$GpuSampleMs, [double]$MaxSamplerSec, [string]$StopFile, [string]$SamplesPath)
    $ErrorActionPreference = 'SilentlyContinue'
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $hasEngBaseline = $false
    $prevTicks = 0.0
    $prevAt = 0.0
    $lastPollAt = -1e9
    $errors = [System.Collections.Generic.List[string]]::new()

    while (-not (Test-Path -LiteralPath $StopFile) -and $sw.Elapsed.TotalSeconds -lt $MaxSamplerSec) {
        Start-Sleep -Milliseconds 250
        if (Test-Path -LiteralPath $StopFile) { break }
        $elapsed = $sw.Elapsed.TotalSeconds
        if (($elapsed - $lastPollAt) -lt ($GpuSampleMs / 1000.0)) { continue }

        $treePids = [System.Collections.Generic.List[int]]::new()
        try {
            $all = @(Get-CimInstance Win32_Process -ErrorAction Stop | Select-Object ProcessId,ParentProcessId)
            $byParent = @{}
            $exists = [System.Collections.Generic.HashSet[int]]::new()
            foreach ($row in $all) {
                $pidInt = [int]$row.ProcessId
                $parentInt = [int]$row.ParentProcessId
                [void]$exists.Add($pidInt)
                if (-not $byParent.ContainsKey($parentInt)) {
                    $byParent[$parentInt] = [System.Collections.Generic.List[int]]::new()
                }
                $byParent[$parentInt].Add($pidInt)
            }
            if ($exists.Contains($RootPid)) {
                $seen = [System.Collections.Generic.HashSet[int]]::new()
                $queue = [System.Collections.Generic.Queue[int]]::new()
                $queue.Enqueue($RootPid)
                while ($queue.Count -gt 0) {
                    $cur = $queue.Dequeue()
                    if ($seen.Add($cur)) {
                        $treePids.Add($cur)
                        if ($byParent.ContainsKey($cur)) {
                            foreach ($ch in $byParent[$cur]) { $queue.Enqueue($ch) }
                        }
                    }
                }
            }
        } catch {
            try {
                $rp = [System.Diagnostics.Process]::GetProcessById($RootPid)
                if ($rp -and -not $rp.HasExited) { $treePids.Add($RootPid) }
            } catch {}
        }

        if ($treePids.Count -eq 0) { continue }
        $lastPollAt = $elapsed

        $dedicated = 0.0
        $committed = 0.0
        $ticks = 0.0
        $memValid = $false
        $engQueryOk = $false
        $luids = [System.Collections.Generic.HashSet[string]]::new()
        $clauses = @($treePids | ForEach-Object { "Name LIKE 'pid_${_}_%'" }) -join ' OR '

        try {
            $mem = @(Get-CimInstance -ErrorAction Stop `
                -ClassName Win32_PerfRawData_GPUPerformanceCounters_GPUProcessMemory `
                -Filter $clauses)
            if ($mem.Count -gt 0) {
                $memValid = $true
                foreach ($row in $mem) {
                    $dedicated += [double]$row.DedicatedUsage
                    $committed += [double]$row.TotalCommitted
                    if ($row.Name -match '_luid_(0x[0-9a-f]+)_(0x[0-9a-f]+)_') {
                        [void]$luids.Add("$($matches[1])_$($matches[2])")
                    }
                }
            }
        } catch { $errors.Add($_.Exception.Message) }

        try {
            $engines = @(Get-CimInstance -ErrorAction Stop `
                -ClassName Win32_PerfRawData_GPUPerformanceCounters_GPUEngine `
                -Filter $clauses)
            if ($engines.Count -gt 0) {
                $engQueryOk = $true
                foreach ($row in $engines) { $ticks += [double]$row.UtilizationPercentage }
            }
        } catch { $errors.Add($_.Exception.Message) }

        $engDeltaValid = $false
        $util = $null
        if ($engQueryOk) {
            if (-not $hasEngBaseline) {
                # First engine counter read establishes baseline so warmup/cumulative ticks do not bias utilization.
                $hasEngBaseline = $true
                $prevTicks = $ticks
                $prevAt = $elapsed
            } else {
                $dt = [Math]::Max(0.001, $elapsed - $prevAt)
                $util = [math]::Round(100.0 * [Math]::Max(0.0, $ticks - $prevTicks) / (1e7 * $dt), 3)
                $prevTicks = $ticks
                $prevAt = $elapsed
                $engDeltaValid = $true
            }
        }

        Add-Content -LiteralPath $SamplesPath -Value (([pscustomobject][ordered]@{
            t_s                 = [math]::Round($elapsed, 3)
            gpu_valid           = [bool]($memValid -or $engDeltaValid)
            gpu_mem_valid       = $memValid
            gpu_eng_valid       = $engDeltaValid
            gpu_dedicated_mb    = if ($memValid) { [math]::Round($dedicated / 1MB, 2) } else { $null }
            gpu_committed_mb    = if ($memValid) { [math]::Round($committed / 1MB, 2) } else { $null }
            gpu_engine_util_pct = $util
            gpu_luids           = @($luids)
        }) | ConvertTo-Json -Compress -Depth 6)
    }
    if ($errors.Count -gt 0) { Add-Content -LiteralPath $SamplesPath -Value ('ERROR ' + ($errors -join '; ')) }
}

New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
$stamp = '{0}-{1}' -f (Get-Date -Format 'yyyyMMdd-HHmmss-fff'), $PID
$base = Join-Path $OutDir "$Label-$stamp"
$stdoutPath = "$base.out"
$stderrPath = "$base.err"
$jsonPath = "$base.json"
$reportPath = "$base.txt"
$samplesPath = "$base.samples.jsonl"
$gpuSamplesPath = "$base.gpu.jsonl"
$stopPath = "$base.stop"

$cores = [int]$env:NUMBER_OF_PROCESSORS
if ($cores -lt 1) { $cores = 1 }
$resolved = $Target
if (Test-Path -LiteralPath $Target) { $resolved = (Resolve-Path -LiteralPath $Target).ProviderPath }
if (-not $ProcessName) { $ProcessName = [IO.Path]::GetFileNameWithoutExtension($resolved) }

$argString = ($Arguments | ForEach-Object {
    $a = [string]$_
    if ($a -match '[\s"`]') { '"' + ($a -replace '"', '\"') + '"' } else { $a }
}) -join ' '

$maxSamplerSec = $Seconds + $WarmupSec + 30.0
$maxRunWaitMs = [int][Math]::Ceiling(($Seconds + $WarmupSec + 10.0) * 1000.0)
$useThreadJob = $null -ne (Get-Command Start-ThreadJob -ErrorAction SilentlyContinue)

$stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
$proc = $null
$sampler = $null
$gpuSampler = $null
$exitCode = $null
$timedOut = $false

try {
    $procArgs = @{
        FilePath               = $resolved
        PassThru               = $true
        RedirectStandardOutput = $stdoutPath
        RedirectStandardError  = $stderrPath
    }
    if (-not [string]::IsNullOrEmpty($argString)) {
        $procArgs['ArgumentList'] = $argString
    }
    $proc = Start-Process @procArgs
    $rootPid = [int]$proc.Id

    $samplerArgs = @($rootPid, $SampleMs, $maxSamplerSec, $stopPath, $samplesPath)
    $gpuArgs = @($rootPid, $GpuSampleMs, $maxSamplerSec, $stopPath, $gpuSamplesPath)
    if ($useThreadJob) {
        $sampler = Start-ThreadJob -ScriptBlock $samplerBlock -ArgumentList $samplerArgs
        $gpuSampler = Start-ThreadJob -ScriptBlock $gpuSamplerBlock -ArgumentList $gpuArgs
    } else {
        $sampler = Start-Job -ScriptBlock $samplerBlock -ArgumentList $samplerArgs
        $gpuSampler = Start-Job -ScriptBlock $gpuSamplerBlock -ArgumentList $gpuArgs
    }

    if (-not $proc.WaitForExit($maxRunWaitMs)) {
        $timedOut = $true
        Stop-TargetProcessTree -RootPid $rootPid
        try { [void]$proc.WaitForExit(3000) } catch {}
    } else {
        try { [void]$proc.WaitForExit(1000) } catch {}
    }
    $exitCode = try { if ($proc.HasExited) { [int]$proc.ExitCode } else { -1 } } catch { -1 }
} finally {
    $stopwatch.Stop()
    try { Set-Content -LiteralPath $stopPath -Value 'stop' -Encoding UTF8 } catch {}
    if ($proc -and -not $proc.HasExited) {
        Stop-TargetProcessTree -RootPid ([int]$proc.Id)
    }
    foreach ($job in @($sampler, $gpuSampler)) {
        if ($null -ne $job) {
            try { [void](Wait-Job -Job $job -Timeout 10) } catch {}
            try { Stop-Job -Job $job -ErrorAction SilentlyContinue } catch {}
            try { Remove-Job -Job $job -Force -ErrorAction SilentlyContinue } catch {}
        }
    }
    Remove-Item -LiteralPath $stopPath -Force -ErrorAction SilentlyContinue
}

if (-not (Test-Path -LiteralPath $stdoutPath)) { Set-Content -LiteralPath $stdoutPath -Value '' -Encoding UTF8 }
if (-not (Test-Path -LiteralPath $stderrPath)) { Set-Content -LiteralPath $stderrPath -Value '' -Encoding UTF8 }

$samples = [System.Collections.Generic.List[object]]::new()
$gpuSamples = [System.Collections.Generic.List[object]]::new()
$gpuErrors = @()
if (Test-Path -LiteralPath $samplesPath) {
    foreach ($line in Get-Content -LiteralPath $samplesPath) {
        try { $samples.Add([pscustomobject]($line | ConvertFrom-Json)) } catch {}
    }
}
if (Test-Path -LiteralPath $gpuSamplesPath) {
    foreach ($line in Get-Content -LiteralPath $gpuSamplesPath) {
        if ($line -like 'ERROR *') { $gpuErrors += $line.Substring(6); continue }
        try { $gpuSamples.Add([pscustomobject]($line | ConvertFrom-Json)) } catch {}
    }
}
foreach ($sample in $samples) {
    $sample.cpu_pct_all_cores = [math]::Round(100.0 * [double]$sample.cpu_seconds / ([Math]::Max(0.001, [double]$sample.wall_delta_s)) / $cores, 3)
}
$parsed = Parse-TargetLines -Path $stdoutPath
$steady = @($samples | Where-Object { $_.t_s -ge $WarmupSec -and $_.t_s -le ($Seconds + 1.0) })
$gpuSteady = @($gpuSamples | Where-Object { $_.t_s -ge $WarmupSec -and $_.t_s -le ($Seconds + 1.0) })
$gpuMemSteady = @($gpuSteady | Where-Object { $_.gpu_mem_valid -and $null -ne $_.gpu_dedicated_mb })
$gpuEngSteady = @($gpuSteady | Where-Object { $_.gpu_eng_valid -and $null -ne $_.gpu_engine_util_pct })
$processTree = if ($samples.Count -gt 0) { @($samples[-1].process_tree) } else { @() }

$cpuPcts = [double[]]@($steady | ForEach-Object { [double]$_.cpu_pct_all_cores })
$cpuSecs = [double[]]@($steady | ForEach-Object { [double]$_.cpu_seconds })
$kernelSecs = [double[]]@($steady | ForEach-Object { [double]$_.cpu_kernel_seconds })
$userSecs = [double[]]@($steady | ForEach-Object { [double]$_.cpu_user_seconds })
$rssMb = [double[]]@($steady | ForEach-Object { [double]$_.rss_mb })
$privateMb = [double[]]@($steady | ForEach-Object { [double]$_.private_mb })
$dedMb = [double[]]@($gpuMemSteady | ForEach-Object { [double]$_.gpu_dedicated_mb })
$comMb = [double[]]@($gpuMemSteady | ForEach-Object { [double]$_.gpu_committed_mb })
$engPct = [double[]]@($gpuEngSteady | ForEach-Object { [double]$_.gpu_engine_util_pct })

$byProcess = Aggregate-CpuByProcess -Samples $steady

$luids = @()
foreach ($sample in $gpuSteady) {
    foreach ($luid in $sample.gpu_luids) {
        if ($luid -notin $luids) { $luids += $luid }
    }
}

$cpuTotalSum = if ($cpuSecs.Count -gt 0) { [double]($cpuSecs | Measure-Object -Sum).Sum } else { 0.0 }
$kernelTotalSum = if ($kernelSecs.Count -gt 0) { [double]($kernelSecs | Measure-Object -Sum).Sum } else { 0.0 }
$userTotalSum = if ($userSecs.Count -gt 0) { [double]($userSecs | Measure-Object -Sum).Sum } else { 0.0 }

$summary = [ordered]@{
    wall_seconds             = [math]::Round($stopwatch.Elapsed.TotalSeconds, 3)
    timed_out                = $timedOut
    steady_samples           = $steady.Count
    gpu_samples              = $gpuSteady.Count
    gpu_mem_samples          = $gpuMemSteady.Count
    gpu_engine_samples       = $gpuEngSteady.Count
    logical_cpus             = $cores
    cpu_pct_all_cores_mean   = [math]::Round((Mean $cpuPcts), 3)
    cpu_pct_all_cores_peak   = [math]::Round((Peak $cpuPcts), 3)
    cpu_seconds_steady       = [math]::Round($cpuTotalSum, 3)
    cpu_kernel_seconds       = [math]::Round($kernelTotalSum, 3)
    cpu_user_seconds         = [math]::Round($userTotalSum, 3)
    rss_mb_mean              = [math]::Round((Mean $rssMb), 2)
    rss_mb_peak              = [math]::Round((Peak $rssMb), 2)
    private_mb_mean          = [math]::Round((Mean $privateMb), 2)
    gpu_dedicated_mb_mean    = if ($dedMb.Count -gt 0) { [math]::Round((Mean $dedMb), 2) } else { $null }
    gpu_dedicated_mb_peak    = if ($dedMb.Count -gt 0) { [math]::Round((Peak $dedMb), 2) } else { $null }
    gpu_committed_mb_mean    = if ($comMb.Count -gt 0) { [math]::Round((Mean $comMb), 2) } else { $null }
    gpu_committed_mb_peak    = if ($comMb.Count -gt 0) { [math]::Round((Peak $comMb), 2) } else { $null }
    gpu_engine_util_pct_mean = if ($engPct.Count -gt 0) { [math]::Round((Mean $engPct), 3) } else { $null }
    gpu_engine_util_pct_peak = if ($engPct.Count -gt 0) { [math]::Round((Peak $engPct), 3) } else { $null }
    mpv_fps_last             = if ($parsed.MpvFps.Count -gt 0) { $parsed.MpvFps[-1] } else { $null }
    mpv_dropped_last         = if ($parsed.MpvDropped.Count -gt 0) { $parsed.MpvDropped[-1] } else { $null }
}

$json = [ordered]@{
    label                 = $Label
    target                = $resolved
    arguments             = $Arguments
    process_name          = $ProcessName
    requested_s           = $Seconds
    warmup_s              = $WarmupSec
    sample_ms             = $SampleMs
    gpu_sample_ms         = $GpuSampleMs
    exit_code             = $exitCode
    timed_out             = $timedOut
    gpu_counter_error     = ($gpuErrors -join '; ')
    gpu_luids             = $luids
    process_tree          = $processTree
    summary               = $summary
    cpu_by_process_steady = $byProcess
    in_process            = $parsed.Fields
    samples               = @($samples)
    gpu_samples           = @($gpuSamples)
}
$json | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $jsonPath -Encoding UTF8

$gpuDedStr = if ($null -ne $summary.gpu_dedicated_mb_mean) {
    '{0:N2} / {1:N2} MB' -f $summary.gpu_dedicated_mb_mean, $summary.gpu_dedicated_mb_peak
} else {
    'n/a (no GPU memory counter samples)'
}
$gpuComStr = if ($null -ne $summary.gpu_committed_mb_mean) {
    '{0:N2} / {1:N2} MB' -f $summary.gpu_committed_mb_mean, $summary.gpu_committed_mb_peak
} else {
    'n/a (no GPU memory counter samples)'
}
$gpuEngStr = if ($null -ne $summary.gpu_engine_util_pct_mean) {
    '{0:N3} / {1:N3} % (sum of engine instances)' -f $summary.gpu_engine_util_pct_mean, $summary.gpu_engine_util_pct_peak
} else {
    'n/a (no GPU engine delta samples)'
}

$lines = [System.Collections.Generic.List[string]]::new()
$lines.Add("=== gpu-profile: $Label ===")
$lines.Add((Format-Line 'target' $resolved))
$lines.Add((Format-Line 'arguments' ($Arguments -join ' ')))
$lines.Add((Format-Line 'wall / steady window' ("{0:N3} s / {1:N3}..{2:N3} s ({3} cpu samples, {4} gpu mem, {5} gpu eng)" -f $summary.wall_seconds, $WarmupSec, $Seconds, $steady.Count, $gpuMemSteady.Count, $gpuEngSteady.Count)))
$lines.Add((Format-Line 'process tree' ($processTree -join ', ')))
$lines.Add((Format-Line 'exit code' ("$exitCode" + $(if ($timedOut) { ' (stopped at duration cap)' } else { '' }))))
$lines.Add('')
$lines.Add('Resource summary (steady window; Windows perf counters, no admin):')
$lines.Add((Format-Line 'CPU tree, mean / peak' ("{0:N3} / {1:N3} % of {2} logical CPUs" -f $summary.cpu_pct_all_cores_mean, $summary.cpu_pct_all_cores_peak, $cores)))
$lines.Add((Format-Line 'CPU tree, kernel / user' ("{0:N3} / {1:N3} CPU-s (total {2:N3})" -f $summary.cpu_kernel_seconds, $summary.cpu_user_seconds, $summary.cpu_seconds_steady)))
$lines.Add((Format-Line 'RSS mean / peak' ("{0:N2} / {1:N2} MB" -f $summary.rss_mb_mean, $summary.rss_mb_peak)))
$lines.Add((Format-Line 'private bytes mean' ("{0:N2} MB" -f $summary.private_mb_mean)))
$lines.Add((Format-Line 'GPU dedicated mean / peak' $gpuDedStr))
$lines.Add((Format-Line 'GPU committed mean / peak' $gpuComStr))
$lines.Add((Format-Line 'GPU engine util mean / peak' $gpuEngStr))
$lines.Add((Format-Line 'GPU LUIDs' ($luids -join ', ')))
if ($gpuErrors.Count -gt 0) { $lines.Add((Format-Line 'GPU counter error' (($gpuErrors | Select-Object -Unique) -join '; '))) }
$lines.Add('CPU by process (steady CPU-s):')
foreach ($entry in $byProcess) { $lines.Add((Format-Line "  $($entry.process)" ("{0:N3}" -f $entry.cpu_seconds_steady))) }
$lines.Add('')
$lines.Add('In-process timings parsed from target stdout:')
foreach ($key in $parsed.Fields.Keys) { $lines.Add((Format-Line "  $key" $parsed.Fields[$key])) }
if ($null -ne $summary.mpv_fps_last) {
    $lines.Add((Format-Line '  mpv fps (last status)' ("{0:N0}" -f $summary.mpv_fps_last)))
    $lines.Add((Format-Line '  mpv dropped (last status)' ("{0:N0}" -f $summary.mpv_dropped_last)))
}
$lines.Add('')
$lines.Add("Artifacts: $jsonPath ; $stdoutPath ; $stderrPath ; $reportPath")
$report = $lines -join [Environment]::NewLine
$report | Set-Content -LiteralPath $reportPath -Encoding UTF8
Write-Output $report

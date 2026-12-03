<#
.SYNOPSIS
  Measure a Nova GPU target (render_probe, gpu_player, mpv, ...) for N seconds.

.DESCRIPTION
  Runs the target directly (so winit gets a real event loop) while a thread job
  samples CPU/RSS per process tree and GPU memory/utilization. Then parses the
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
    [string]$OutDir = (Join-Path $PSScriptRoot 'results')
)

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

function Mean {
    param([double[]]$Values)
    if ($Values.Count -eq 0) { return 0.0 }
    $sum = 0.0
    foreach ($value in $Values) { $sum += $value }
    return $sum / $Values.Count
}

function Peak {
    param([double[]]$Values)
    if ($Values.Count -eq 0) { return 0.0 }
    return ($Values | Measure-Object -Maximum).Maximum
}

function Format-Line {
    param([string]$Key, [string]$Value)
    '{0,-38} {1}' -f $Key, $Value
}

$samplerBlock = {
    param([string]$Name, [int]$SampleMs, [int]$GpuSampleMs, [string]$StopFile, [string]$SamplesPath)
    $ErrorActionPreference = 'SilentlyContinue'
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $known = @{}
    $previous = $null
    $prevAt = 0.0
    $prevGpuTicks = 0.0
    $prevGpuAt = 0.0
    $lastGpu = $null
    $errors = [System.Collections.Generic.List[string]]::new()

    while (-not (Test-Path -LiteralPath $StopFile) -and $sw.Elapsed.TotalSeconds -lt 90) {
        Start-Sleep -Milliseconds $SampleMs
        $roots = @([System.Diagnostics.Process]::GetProcessesByName($Name))
        if ($roots.Count -eq 0) { continue }
        if ($known.Count -eq 0) {
            $all = [System.Diagnostics.Process]::GetProcesses()
            $byParent = @{}
            $byId = @{}
            foreach ($p in $all) {
                $byId[$p.Id] = $p
                try { $parentId = $p.Parent.Id } catch { continue }
                if ($null -eq $parentId) { continue }
                if (-not $byParent.ContainsKey($parentId)) { $byParent[$parentId] = [System.Collections.Generic.List[object]]::new() }
                $byParent[$parentId].Add($p)
            }
            $queue = [System.Collections.Generic.Queue[int]]::new()
            foreach ($root in $roots) { $queue.Enqueue($root.Id) }
            $seen = [System.Collections.Generic.HashSet[int]]::new()
            while ($queue.Count -gt 0) {
                $id = $queue.Dequeue()
                if (-not $seen.Add($id)) { continue }
                if ($byId.ContainsKey($id)) {
                    $known[$id] = [string]$byId[$id].ProcessName
                    foreach ($child in $byParent[$id]) { $queue.Enqueue($child.Id) }
                }
            }
            $previous = @{}
            $prevAt = $sw.Elapsed.TotalSeconds
        }

        $elapsed = $sw.Elapsed.TotalSeconds
        $deltaWall = [Math]::Max(0.001, $elapsed - $prevAt)
        $prevAt = $elapsed
        $snapshot = @{}
        $cpuSeconds = 0.0
        $kernelSeconds = 0.0
        $userSeconds = 0.0
        $rssBytes = 0.0
        $privateBytes = 0.0
        $perProcess = [ordered]@{}
        foreach ($id in @($known.Keys)) {
            try {
                $p = [System.Diagnostics.Process]::GetProcessById($id)
                if ($p.ProcessName -ne $known[$id]) { continue }
                $current = [pscustomobject]@{
                    Cpu = $p.TotalProcessorTime.TotalSeconds
                    Kernel = $p.PrivilegedProcessorTime.TotalSeconds
                    User = $p.UserProcessorTime.TotalSeconds
                    Rss = [double]$p.WorkingSet64
                    Private = [double]$p.PrivateMemorySize64
                }
                $snapshot[$id] = $current
                $delta = 0.0
                $kd = 0.0
                $ud = 0.0
                if ($null -ne $previous -and $previous.ContainsKey($id)) {
                    $delta = [Math]::Max(0.0, $current.Cpu - $previous[$id].Cpu)
                    $kd = [Math]::Max(0.0, $current.Kernel - $previous[$id].Kernel)
                    $ud = [Math]::Max(0.0, $current.User - $previous[$id].User)
                }
                $cpuSeconds += $delta
                $kernelSeconds += $kd
                $userSeconds += $ud
                $rssBytes += $current.Rss
                $privateBytes += $current.Private
                $perProcess["$($known[$id])#$id"] = [math]::Round($delta, 6)
            } catch { }
        }
        $previous = $snapshot

        $sample = [pscustomobject][ordered]@{
            t_s                 = [math]::Round($elapsed, 3)
            cpu_pct_all_cores   = 0.0
            cpu_seconds         = [math]::Round($cpuSeconds, 6)
            cpu_kernel_seconds  = [math]::Round($kernelSeconds, 6)
            cpu_user_seconds    = [math]::Round($userSeconds, 6)
            rss_mb              = [math]::Round($rssBytes / 1MB, 2)
            private_mb          = [math]::Round($privateBytes / 1MB, 2)
            cpu_by_process_s    = $perProcess
            process_tree        = @($known.Keys | ForEach-Object { "$($known[$_])#$_" })
            wall_delta_s        = [math]::Round($deltaWall, 3)
        }
        Add-Content -LiteralPath $SamplesPath -Value ($sample | ConvertTo-Json -Compress -Depth 6)
    }
}

$gpuSamplerBlock = {
    param([string]$Name, [int]$GpuSampleMs, [string]$StopFile, [string]$SamplesPath)
    $ErrorActionPreference = 'SilentlyContinue'
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $prevTicks = 0.0
    $prevAt = 0.0
    $errors = [System.Collections.Generic.List[string]]::new()
    while (-not (Test-Path -LiteralPath $StopFile) -and $sw.Elapsed.TotalSeconds -lt 90) {
        Start-Sleep -Milliseconds 250
        $roots = @([System.Diagnostics.Process]::GetProcessesByName($Name))
        if ($roots.Count -eq 0) { continue }
        $rootId = $roots[0].Id
        $elapsed = $sw.Elapsed.TotalSeconds
        if ($elapsed - $prevAt -lt ($GpuSampleMs / 1000.0)) { continue }
        $dedicated = 0.0
        $committed = 0.0
        $ticks = 0.0
        $luids = [System.Collections.Generic.HashSet[string]]::new()
        try {
            $mem = @(Get-CimInstance -ErrorAction Stop `
                -ClassName Win32_PerfRawData_GPUPerformanceCounters_GPUProcessMemory `
                -Filter "Name LIKE 'pid_${rootId}_%'")
            foreach ($row in $mem) {
                $dedicated += [double]$row.DedicatedUsage
                $committed += [double]$row.TotalCommitted
                if ($row.Name -match '_luid_(0x[0-9a-f]+)_(0x[0-9a-f]+)_') { [void]$luids.Add("$($matches[1])_$($matches[2])") }
            }
        } catch { $errors.Add($_.Exception.Message) }
        try {
            $engines = @(Get-CimInstance -ErrorAction Stop `
                -ClassName Win32_PerfRawData_GPUPerformanceCounters_GPUEngine `
                -Filter "Name LIKE 'pid_${rootId}_%'")
            foreach ($row in $engines) { $ticks += [double]$row.UtilizationPercentage }
        } catch { $errors.Add($_.Exception.Message) }
        $util = 0.0
        if ($prevTicks -gt 0 -or $ticks -gt 0) {
            $util = 100.0 * [Math]::Max(0.0, $ticks - $prevTicks) / (1e7 * [Math]::Max(0.001, $elapsed - $prevAt))
        }
        $prevTicks = $ticks
        $prevAt = $elapsed
        Add-Content -LiteralPath $SamplesPath -Value (( [pscustomobject][ordered]@{
            t_s                 = [math]::Round($elapsed, 3)
            gpu_valid           = $true
            gpu_dedicated_mb    = [math]::Round($dedicated / 1MB, 2)
            gpu_committed_mb    = [math]::Round($committed / 1MB, 2)
            gpu_engine_util_pct = [math]::Round($util, 3)
            gpu_luids           = @($luids)
        }) | ConvertTo-Json -Compress -Depth 6)
    }
    if ($errors.Count -gt 0) { Add-Content -LiteralPath $SamplesPath -Value ("ERROR " + ($errors -join '; ')) }
}

New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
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

$stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
$sampler = Start-ThreadJob -ScriptBlock $samplerBlock -ArgumentList @($ProcessName, $SampleMs, $GpuSampleMs, $stopPath, $samplesPath)
$gpuSampler = Start-ThreadJob -ScriptBlock $gpuSamplerBlock -ArgumentList @($ProcessName, $GpuSampleMs, $stopPath, $gpuSamplesPath)
Start-Sleep -Milliseconds 200
& $resolved @Arguments 2>&1 | Tee-Object -FilePath $stdoutPath | Out-Null
$exitCode = $LASTEXITCODE
$stopwatch.Stop()
Set-Content -LiteralPath $stopPath -Value 'stop' -Encoding UTF8
$sampler | Wait-Job | Out-Null
$gpuSampler | Wait-Job | Out-Null
$sampler | Remove-Job -Force
$gpuSampler | Remove-Job -Force

$samples = [System.Collections.Generic.List[object]]::new()
$gpuSamples = [System.Collections.Generic.List[object]]::new()
$gpuErrors = @()
if (Test-Path -LiteralPath $samplesPath) {
    foreach ($line in Get-Content -LiteralPath $samplesPath) {
        try { $samples.Add([pscustomobject]($line | ConvertFrom-Json)) } catch { }
    }
}
if (Test-Path -LiteralPath $gpuSamplesPath) {
    foreach ($line in Get-Content -LiteralPath $gpuSamplesPath) {
        if ($line -like 'ERROR *') { $gpuErrors += $line.Substring(6); continue }
        try { $gpuSamples.Add([pscustomobject]($line | ConvertFrom-Json)) } catch { }
    }
}
foreach ($sample in $samples) {
    $sample.cpu_pct_all_cores = [math]::Round(100.0 * [double]$sample.cpu_seconds / ([Math]::Max(0.001, [double]$sample.wall_delta_s)) / $cores, 3)
}
$parsed = Parse-TargetLines -Path $stdoutPath
$steady = @($samples | Where-Object { $_.t_s -ge $WarmupSec -and $_.t_s -le ($Seconds + 1.0) })
$gpuSteady = @($gpuSamples | Where-Object { $_.t_s -ge $WarmupSec -and $_.t_s -le ($Seconds + 1.0) })
$processTree = if ($samples.Count -gt 0) { @($samples[0].process_tree) } else { @() }

$cpuPcts = [double[]]@($steady | ForEach-Object { [double]$_.cpu_pct_all_cores })
$cpuSecs = [double[]]@($steady | ForEach-Object { [double]$_.cpu_seconds })
$rssMb = [double[]]@($steady | ForEach-Object { [double]$_.rss_mb })
$privateMb = [double[]]@($steady | ForEach-Object { [double]$_.private_mb })
$dedMb = [double[]]@($gpuSteady | ForEach-Object { [double]$_.gpu_dedicated_mb })
$comMb = [double[]]@($gpuSteady | ForEach-Object { [double]$_.gpu_committed_mb })
$engPct = [double[]]@($gpuSteady | ForEach-Object { [double]$_.gpu_engine_util_pct })

$cpuByPid = @{}
foreach ($sample in $steady) {
    foreach ($key in $sample.cpu_by_process_s.Keys) {
        if (-not $cpuByPid.ContainsKey($key)) { $cpuByPid[$key] = 0.0 }
        $cpuByPid[$key] += [double]$sample.cpu_by_process_s[$key]
    }
}
$byProcess = @()
foreach ($key in ($cpuByPid.Keys | Sort-Object)) {
    $byProcess += [pscustomobject]@{ process = $key; cpu_seconds_steady = [math]::Round($cpuByPid[$key], 3) }
}
$luids = @()
foreach ($sample in $gpuSteady) { foreach ($luid in $sample.gpu_luids) { if ($luid -notin $luids) { $luids += $luid } } }

$summary = [ordered]@{
    wall_seconds             = [math]::Round($stopwatch.Elapsed.TotalSeconds, 3)
    steady_samples           = $steady.Count
    gpu_samples              = $gpuSteady.Count
    logical_cpus             = $cores
    cpu_pct_all_cores_mean   = [math]::Round((Mean $cpuPcts), 3)
    cpu_pct_all_cores_peak   = [math]::Round((Peak $cpuPcts), 3)
    cpu_seconds_steady       = [math]::Round(($cpuSecs | Measure-Object -Sum).Sum, 3)
    cpu_kernel_seconds       = [math]::Round(([double[]]@($steady | ForEach-Object { [double]$_.cpu_kernel_seconds }) | Measure-Object -Sum).Sum, 3)
    cpu_user_seconds         = [math]::Round(([double[]]@($steady | ForEach-Object { [double]$_.cpu_user_seconds }) | Measure-Object -Sum).Sum, 3)
    rss_mb_mean              = [math]::Round((Mean $rssMb), 2)
    rss_mb_peak              = [math]::Round((Peak $rssMb), 2)
    private_mb_mean          = [math]::Round((Mean $privateMb), 2)
    gpu_dedicated_mb_mean    = [math]::Round((Mean $dedMb), 2)
    gpu_dedicated_mb_peak    = [math]::Round((Peak $dedMb), 2)
    gpu_committed_mb_mean    = [math]::Round((Mean $comMb), 2)
    gpu_committed_mb_peak    = [math]::Round((Peak $comMb), 2)
    gpu_engine_util_pct_mean = [math]::Round((Mean $engPct), 3)
    gpu_engine_util_pct_peak = [math]::Round((Peak $engPct), 3)
    mpv_fps_last             = if ($parsed.MpvFps.Count -gt 0) { $parsed.MpvFps[-1] } else { $null }
    mpv_dropped_last         = if ($parsed.MpvDropped.Count -gt 0) { $parsed.MpvDropped[-1] } else { $null }
}

$json = [ordered]@{
    label            = $Label
    target           = $resolved
    arguments        = $Arguments
    process_name     = $ProcessName
    requested_s      = $Seconds
    warmup_s         = $WarmupSec
    sample_ms        = $SampleMs
    gpu_sample_ms    = $GpuSampleMs
    exit_code        = $exitCode
    gpu_counter_error = ($gpuErrors -join '; ')
    gpu_luids        = $luids
    process_tree     = $processTree
    summary          = $summary
    cpu_by_process_steady = $byProcess
    in_process       = $parsed.Fields
    samples          = @($samples)
    gpu_samples      = @($gpuSamples)
}
$json | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $jsonPath -Encoding UTF8

$lines = [System.Collections.Generic.List[string]]::new()
$lines.Add("=== gpu-profile: $Label ===")
$lines.Add((Format-Line 'target' $resolved))
$lines.Add((Format-Line 'arguments' ($Arguments -join ' ')))
$lines.Add((Format-Line 'wall / steady window' ("{0:N3} s / {1:N3}..{2:N3} s ({3} cpu samples, {4} gpu samples)" -f $summary.wall_seconds, $WarmupSec, $Seconds, $steady.Count, $gpuSteady.Count)))
$lines.Add((Format-Line 'process tree' ($processTree -join ', ')))
$lines.Add((Format-Line 'exit code' "$exitCode"))
$lines.Add('')
$lines.Add('Resource summary (steady window; Windows perf counters, no admin):')
$lines.Add((Format-Line 'CPU tree, mean / peak' ("{0:N3} / {1:N3} % of {2} logical CPUs" -f $summary.cpu_pct_all_cores_mean, $summary.cpu_pct_all_cores_peak, $cores)))
$lines.Add((Format-Line 'CPU tree, kernel / user' ("{0:N3} / {1:N3} CPU-s (total {2:N3})" -f $summary.cpu_kernel_seconds, $summary.cpu_user_seconds, $summary.cpu_seconds_steady)))
$lines.Add((Format-Line 'RSS mean / peak' ("{0:N2} / {1:N2} MB" -f $summary.rss_mb_mean, $summary.rss_mb_peak)))
$lines.Add((Format-Line 'private bytes mean' ("{0:N2} MB" -f $summary.private_mb_mean)))
$lines.Add((Format-Line 'GPU dedicated mean / peak' ("{0:N2} / {1:N2} MB" -f $summary.gpu_dedicated_mb_mean, $summary.gpu_dedicated_mb_peak)))
$lines.Add((Format-Line 'GPU committed mean / peak' ("{0:N2} / {1:N2} MB" -f $summary.gpu_committed_mb_mean, $summary.gpu_committed_mb_peak)))
$lines.Add((Format-Line 'GPU engine util mean / peak' ("{0:N3} / {1:N3} % (sum of engine instances)" -f $summary.gpu_engine_util_pct_mean, $summary.gpu_engine_util_pct_peak)))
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

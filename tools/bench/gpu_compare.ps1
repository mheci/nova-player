<#
.SYNOPSIS
Repeatable Nova GPU-vs-mpv benchmark harness.
#>
[CmdletBinding()]
param(
  [string]$File = 'D:\movies\The Odyssey 2026 1080p BluRay HEVC x265 5.1 BONE.mkv',
  [int]$DurationSeconds = 10,
  [string]$NovaExe = '',
  [string]$MpvExe = '',
  [string]$OutDir = '',
  [string]$DisplayTarget = 'DP-2',
  [int]$WindowX = -1,
  [int]$WindowY = -1,
  [int]$WindowWidth = 1280,
  [int]$WindowHeight = 720,
  [int]$SampleIntervalMs = 500,
  [switch]$SkipNova,
  [switch]$SkipMpv
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Resolve-RepoRoot {
  return (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
}

$RepoRoot = Resolve-RepoRoot
if (-not $OutDir) { $OutDir = Join-Path $RepoRoot 'artifacts\bench' }
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

$timestamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$csvPath = Join-Path $OutDir "gpu-compare-$timestamp.csv"
$mdPath = Join-Path $OutDir "gpu-compare-$timestamp.md"

function Find-Mpv {
  if ($MpvExe) { return (Resolve-Path $MpvExe).Path }
  $cmd = Get-Command mpv -ErrorAction SilentlyContinue
  if ($cmd) { return $cmd.Source }
  $candidates = @(
    'C:\Program Files\MPV Player\mpv.exe',
    'C:\Program Files\mpv\mpv.exe',
    'C:\Program Files (x86)\mpv\mpv.exe',
    (Join-Path $env:LOCALAPPDATA 'Programs\mpv\mpv.exe'),
    (Join-Path $env:USERPROFILE 'scoop\apps\mpv\current\mpv.exe'),
    (Join-Path $env:USERPROFILE 'scoop\shims\mpv.exe')
  )
  foreach ($c in $candidates) { if (Test-Path $c) { return $c } }
  throw 'mpv executable not found. Pass -MpvExe.'
}

function Find-Nova {
  if ($NovaExe) {
    if (Test-Path $NovaExe) { return @{ Path = (Resolve-Path $NovaExe).Path; Kind = 'nova-gpu-player'; Missing = $false } }
    throw "NovaExe not found: $NovaExe"
  }
  $preferred = Join-Path $RepoRoot 'target\release\nova-gpu-player.exe'
  if (Test-Path $preferred) { return @{ Path = (Resolve-Path $preferred).Path; Kind = 'nova-gpu-player'; Missing = $false } }
  $fallback = Join-Path $RepoRoot 'target\release\render_probe.exe'
  if (Test-Path $fallback) { return @{ Path = (Resolve-Path $fallback).Path; Kind = 'render_probe'; Missing = $false; Note = 'nova-gpu-player.exe missing; used render_probe fallback' } }
  return @{ Path = $null; Kind = 'nova-gpu-player'; Missing = $true; Note = 'target/release/nova-gpu-player.exe and target/release/render_probe.exe not found' }
}

Add-Type -AssemblyName System.Windows.Forms
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class Win32Bench {
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr hWnd, IntPtr hWndInsertAfter, int X, int Y, int cx, int cy, uint uFlags);
  [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr hWnd);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT lpRect);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc lpEnumFunc, IntPtr lParam);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
  public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
  public static readonly IntPtr HWND_TOP = IntPtr.Zero;
  public const uint SWP_NOZORDER = 0x0004;
  public const uint SWP_SHOWWINDOW = 0x0040;
}
"@

function Get-TargetScreen {
  $screens = [System.Windows.Forms.Screen]::AllScreens
  $match = $screens | Where-Object { $_.DeviceName -like "*$DisplayTarget*" } | Select-Object -First 1
  if (-not $match) {
    # Try display config friendly name via WMI/CIM display path is awkward; fall back to primary and warn.
    $match = $screens | Where-Object { $_.Primary } | Select-Object -First 1
    return @{ Screen = $match; Warning = "DisplayTarget '$DisplayTarget' not found by device name; fell back to primary $($match.DeviceName)" }
  }
  return @{ Screen = $match; Warning = $null }
}

function Get-ProcessTree {
  param([int]$RootPid)
  $all = Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,Name
  $set = New-Object 'System.Collections.Generic.HashSet[int]'
  $queue = New-Object 'System.Collections.Generic.Queue[int]'
  $queue.Enqueue($RootPid)
  while ($queue.Count -gt 0) {
    $cur = $queue.Dequeue()
    if ($set.Add($cur)) {
      foreach ($child in $all | Where-Object { $_.ParentProcessId -eq $cur }) {
        $queue.Enqueue([int]$child.ProcessId)
      }
    }
  }
  return @($set)
}

function Get-MainWindowHandle {
  param([int]$TargetProcId, [int]$TimeoutMs = 15000)
  $sw = [Diagnostics.Stopwatch]::StartNew()
  while ($sw.ElapsedMilliseconds -lt $TimeoutMs) {
    $handles = New-Object System.Collections.Generic.List[IntPtr]
    $cb = [Win32Bench+EnumWindowsProc]{
      param($hWnd, $lParam)
      if ([Win32Bench]::IsWindowVisible($hWnd)) {
        $procId = 0
        [void][Win32Bench]::GetWindowThreadProcessId($hWnd, [ref]$procId)
        if ($procId -eq $lParam.ToInt32()) {
          $script:__found.Add($hWnd)
        }
      }
      return $true
    }
    $script:__found = $handles
    [void][Win32Bench]::EnumWindows($cb, [IntPtr]$TargetProcId)
    if ($handles.Count -gt 0) {
      # Prefer largest visible window.
      $best = $null; $bestArea = -1
      foreach ($h in $handles) {
        $rect = New-Object Win32Bench+RECT
        if ([Win32Bench]::GetWindowRect($h, [ref]$rect)) {
          $area = [Math]::Max(0, $rect.Right - $rect.Left) * [Math]::Max(0, $rect.Bottom - $rect.Top)
          if ($area -gt $bestArea) { $bestArea = $area; $best = $h }
        }
      }
      if ($best -and $bestArea -gt 10000) { return $best }
    }
    Start-Sleep -Milliseconds 250
  }
  return [IntPtr]::Zero
}

function Move-WindowToScreen {
  param([IntPtr]$Handle, $Screen, [int]$XOff, [int]$YOff, [int]$W, [int]$H)
  if ($Handle -eq [IntPtr]::Zero) { return $false }
  $x = $Screen.Bounds.X + $XOff
  $y = $Screen.Bounds.Y + $YOff
  return [Win32Bench]::SetWindowPos($Handle, [Win32Bench]::HWND_TOP, $x, $y, $W, $H, [Win32Bench]::SWP_NOZORDER -bor [Win32Bench]::SWP_SHOWWINDOW)
}

function Get-GpuCountersForPids {
  param([int[]]$Pids)
  $result = @{ DedicatedBytes = 0.0; CommittedBytes = 0.0; Engine3DPct = 0.0; EngineTotalPct = 0.0; Available = $false }
  if (-not $Pids -or $Pids.Count -eq 0) { return $result }
  $pidSet = @{}
  foreach ($p in $Pids) { $pidSet[[string]$p] = $true }
  try {
    $memSamples = (Get-Counter '\GPU Process Memory(*)\*' -ErrorAction Stop).CounterSamples
    foreach ($s in $memSamples) {
      if ($s.Path -match 'pid_(\d+)') {
        $spid = $Matches[1]
        if ($pidSet.ContainsKey($spid)) {
          $result.Available = $true
          if ($s.Path -like '*Dedicated Usage*') { $result.DedicatedBytes += [double]$s.CookedValue }
          if ($s.Path -like '*Total Committed*') { $result.CommittedBytes += [double]$s.CookedValue }
        }
      }
    }
  } catch {}
  try {
    $engSamples = (Get-Counter '\GPU Engine(*)\Utilization Percentage' -ErrorAction Stop).CounterSamples
    foreach ($s in $engSamples) {
      if ($s.Path -match 'pid_(\d+)') {
        $spid = $Matches[1]
        if ($pidSet.ContainsKey($spid)) {
          $result.Available = $true
          $val = [double]$s.CookedValue
          $result.EngineTotalPct += $val
          if ($s.Path -match 'engtype_3D') { $result.Engine3DPct += $val }
        }
      }
    }
  } catch {}
  return $result
}

function Sample-ProcessMetrics {
  param([int]$RootPid)
  $tree = @(Get-ProcessTree -RootPid $RootPid)
  $procs = @()
  foreach ($procId in $tree) {
    try { $procs += Get-Process -Id $procId -ErrorAction Stop } catch {}
  }
  $cpu = 0.0; $ws = 0.0; $priv = 0.0
  foreach ($p in $procs) {
    try { $ws += [double]$p.WorkingSet64 } catch {}
    try { $priv += [double]$p.PrivateMemorySize64 } catch {}
  }
  $gpu = Get-GpuCountersForPids -Pids $tree
  return @{
    Pids = $tree
    CpuSeconds = ($procs | ForEach-Object { try { $_.CPU } catch { 0.0 } } | Measure-Object -Sum).Sum
    WorkingSetBytes = $ws
    PrivateBytes = $priv
    GpuDedicatedBytes = $gpu.DedicatedBytes
    GpuCommittedBytes = $gpu.CommittedBytes
    GpuEngine3DPct = $gpu.Engine3DPct
    GpuEngineTotalPct = $gpu.EngineTotalPct
    GpuCountersAvailable = $gpu.Available
  }
}

$script:MpvReqId = 0
function Send-MpvCommand {
  param([string]$PipeName, [object]$Command)
  try {
    $script:MpvReqId++
    $cmd = @{}
    foreach ($k in $Command.Keys) { $cmd[$k] = $Command[$k] }
    $cmd['request_id'] = $script:MpvReqId
    $pipe = New-Object System.IO.Pipes.NamedPipeClientStream('.', $PipeName, [System.IO.Pipes.PipeDirection]::InOut)
    $pipe.Connect(1000)
    $writer = New-Object System.IO.StreamWriter($pipe)
    $reader = New-Object System.IO.StreamReader($pipe)
    $writer.AutoFlush = $true
    $json = $cmd | ConvertTo-Json -Compress -Depth 5
    $writer.WriteLine($json)
    Start-Sleep -Milliseconds 100
    $deadline = [DateTime]::UtcNow.AddMilliseconds(500)
    while ([DateTime]::UtcNow -lt $deadline) {
      while ($pipe.DataAvailable) {
        $line = $reader.ReadLine()
        if (-not $line) { continue }
        try {
          $obj = $line | ConvertFrom-Json -ErrorAction Stop
          if ($obj.PSObject.Properties['request_id'] -and $obj.request_id -eq $script:MpvReqId) {
            $pipe.Dispose()
            return $obj
          }
        } catch {}
      }
      Start-Sleep -Milliseconds 20
    }
    $pipe.Dispose()
  } catch {}
  return $null
}

function Get-MpvStats {
  param([string]$PipeName)
  $stats = @{ PresentedFps = $null; DroppedFrames = $null; VoDelayedFrames = $null; DecoderFrameDropCount = $null; Avsync = $null }
  foreach ($prop in @(
    @{k='PresentedFps'; n='estimated-vf-fps'},
    @{k='DroppedFrames'; n='frame-drop-count'},
    @{k='VoDelayedFrames'; n='vo-delayed-frame-count'},
    @{k='DecoderFrameDropCount'; n='decoder-frame-drop-count'},
    @{k='Avsync'; n='avsync'}
  )) {
    $r = Send-MpvCommand -PipeName $PipeName -Command @{ command = @('get_property', $prop.n) }
    if ($r -and $r.error -eq 'success') { $stats[$prop.k] = $r.data }
  }
  return $stats
}

function Parse-NumberOrNull {
  param($Value)
  if ($null -eq $Value) { return $null }
  try { return [double]$Value } catch { return $null }
}

function Format-Num {
  param($Value, [string]$Fmt = '0.###')
  if ($null -eq $Value) { return 'NA' }
  try { return ([double]$Value).ToString($Fmt, [System.Globalization.CultureInfo]::InvariantCulture) } catch { return 'NA' }
}

function Fmt-OrEmpty($v, [int]$decimals = 2) {
  if ($null -eq $v -or $v -eq '') { return '' }
  try { return [math]::Round([double]$v, $decimals) } catch { return '' }
}

function New-ResultRow {
  param(
    [string]$Player, [string]$Binary, [string]$Status, [string]$Note,
    $WallSeconds, [int]$Samples,
    $CpuAvgPct, $CpuMaxPct,
    $WsAvgMb, $WsMaxMb,
    $PrivAvgMb, $PrivMaxMb,
    $GpuDedicatedAvgMb, $GpuDedicatedMaxMb,
    $GpuCommittedAvgMb, $GpuCommittedMaxMb,
    $Gpu3DAvgPct, $Gpu3DMaxPct,
    $PresentedFps, $DroppedFrames, $LateFrames, [string]$MetricsSource
  )
  [pscustomobject]@{
    timestamp = (Get-Date).ToString('o')
    player = $Player
    binary = $Binary
    file = $File
    display_target = $DisplayTarget
    duration_target_s = $DurationSeconds
    wall_duration_s = Fmt-OrEmpty $WallSeconds 3
    samples = $Samples
    cpu_avg_pct = Fmt-OrEmpty $CpuAvgPct 2
    cpu_max_pct = Fmt-OrEmpty $CpuMaxPct 2
    working_set_avg_mb = Fmt-OrEmpty $WsAvgMb 2
    working_set_max_mb = Fmt-OrEmpty $WsMaxMb 2
    private_avg_mb = Fmt-OrEmpty $PrivAvgMb 2
    private_max_mb = Fmt-OrEmpty $PrivMaxMb 2
    gpu_dedicated_avg_mb = Fmt-OrEmpty $GpuDedicatedAvgMb 2
    gpu_dedicated_max_mb = Fmt-OrEmpty $GpuDedicatedMaxMb 2
    gpu_committed_avg_mb = Fmt-OrEmpty $GpuCommittedAvgMb 2
    gpu_committed_max_mb = Fmt-OrEmpty $GpuCommittedMaxMb 2
    gpu_engine_3d_avg_pct = Fmt-OrEmpty $Gpu3DAvgPct 2
    gpu_engine_3d_max_pct = Fmt-OrEmpty $Gpu3DMaxPct 2
    presented_fps = Fmt-OrEmpty $PresentedFps 3
    dropped_frames = Fmt-OrEmpty $DroppedFrames 3
    late_frames = Fmt-OrEmpty $LateFrames 3
    metrics_source = $MetricsSource
    status = $Status
    note = $Note
  }
}

function Invoke-BenchRun {
  param(
    [string]$Player,
    [string]$Exe,
    [string[]]$ArgList,
    [string]$MpvPipeName = $null,
    [string]$StdoutLog,
    [string]$StderrLog,
    [string]$MetricsSource
  )
  $screenInfo = Get-TargetScreen
  $screen = $screenInfo.Screen
  if ($screenInfo.Warning) { Write-Warning $screenInfo.Warning }
  $xOff = if ($WindowX -ge 0) { $WindowX } else { 40 + (Get-Random -Minimum 0 -Maximum 120) }
  $yOff = if ($WindowY -ge 0) { $WindowY } else { 40 + (Get-Random -Minimum 0 -Maximum 120) }

  $sw = [Diagnostics.Stopwatch]::StartNew()
  $argString = ($ArgList | ForEach-Object {
    $a = [string]$_
    if ($a -match '[\s"`]') { '"' + ($a -replace '"', '\"') + '"' } else { $a }
  }) -join ' '
  $p = Start-Process -FilePath $Exe -ArgumentList $argString -PassThru -RedirectStandardOutput $StdoutLog -RedirectStandardError $StderrLog
  $rootPid = $p.Id
  $note = ''
  try {
    Start-Sleep -Milliseconds 800
    $hwnd = Get-MainWindowHandle -TargetProcId $rootPid -TimeoutMs 15000
    if ($hwnd -ne [IntPtr]::Zero) {
      [void](Move-WindowToScreen -Handle $hwnd -Screen $screen -XOff $xOff -YOff $yOff -W $WindowWidth -H $WindowHeight)
      $note = "window moved to $($screen.DeviceName)+$xOff+$yOff ${WindowWidth}x${WindowHeight}"
    } else {
      $note = "no main window found for pid $rootPid; sampling process tree only"
    }

    $logical = [Environment]::ProcessorCount
    $samples = New-Object System.Collections.Generic.List[object]
    $prevCpu = $null
    $prevT = $null
    $lastMpvStats = $null
    while (-not $p.HasExited -and $sw.Elapsed.TotalSeconds -lt ($DurationSeconds + 5)) {
      Start-Sleep -Milliseconds $SampleIntervalMs
      $now = $sw.Elapsed.TotalSeconds
      $m = Sample-ProcessMetrics -RootPid $rootPid
      $cpuPct = $null
      if ($null -ne $prevCpu -and $null -ne $prevT) {
        $dt = $now - $prevT
        if ($dt -gt 0) { $cpuPct = (($m.CpuSeconds - $prevCpu) / $dt / $logical) * 100.0 }
      }
      $prevCpu = $m.CpuSeconds
      $prevT = $now
      if ($MpvPipeName) { $lastMpvStats = Get-MpvStats -PipeName $MpvPipeName }
      $samples.Add([pscustomobject]@{
        t = $now
        cpu_pct = $cpuPct
        ws_mb = $m.WorkingSetBytes / 1MB
        priv_mb = $m.PrivateBytes / 1MB
        gpu_ded_mb = $m.GpuDedicatedBytes / 1MB
        gpu_com_mb = $m.GpuCommittedBytes / 1MB
        gpu3d_pct = $m.GpuEngine3DPct
        gpu_total_pct = $m.GpuEngineTotalPct
        gpu_avail = $m.GpuCountersAvailable
        pids = ($m.Pids -join ',')
      }) | Out-Null
      if ($sw.Elapsed.TotalSeconds -ge $DurationSeconds) { break }
    }

    if (-not $p.HasExited) {
      try { Stop-Process -Id $rootPid -Force -ErrorAction SilentlyContinue } catch {}
      try { $p.WaitForExit(5000) | Out-Null } catch {}
    } else {
      try { $p.WaitForExit(1000) | Out-Null } catch {}
    }
    $wall = $sw.Elapsed.TotalSeconds
    $validCpu = @($samples | Where-Object { $null -ne $_.cpu_pct } | ForEach-Object { [double]$_.cpu_pct })
    $wsVals = @($samples | ForEach-Object { [double]$_.ws_mb })
    $privVals = @($samples | ForEach-Object { [double]$_.priv_mb })
    $gDed = @($samples | ForEach-Object { [double]$_.gpu_ded_mb })
    $gCom = @($samples | ForEach-Object { [double]$_.gpu_com_mb })
    $g3d = @($samples | ForEach-Object { [double]$_.gpu3d_pct })

    $presentedFps = $null; $dropped = $null; $late = $null
    if ($lastMpvStats) {
      $presentedFps = Parse-NumberOrNull $lastMpvStats.PresentedFps
      $droppedRaw = Parse-NumberOrNull $lastMpvStats.DroppedFrames
      $decoderDrop = Parse-NumberOrNull $lastMpvStats.DecoderFrameDropCount
      $dropped = $droppedRaw
      $late = Parse-NumberOrNull $lastMpvStats.VoDelayedFrames
      if ($null -ne $decoderDrop -and $null -ne $dropped) { $note += "; mpv decoder-drop=$decoderDrop vo-drop=$dropped" }
    }

    # Fallback: parse mpv logs for dropped/late if IPC unavailable
    if ($Player -eq 'mpv' -and $null -eq $dropped -and (Test-Path $StderrLog)) {
      $log = Get-Content $StderrLog -Raw -ErrorAction SilentlyContinue
      if ($log -match 'Dropped:\s*(\d+)') { $dropped = [double]$Matches[1] }
      if ($log -match 'VO-delayed:\s*(\d+)') { $late = [double]$Matches[1] }
    }

    $status = if ($samples.Count -gt 0) { 'ok' } else { 'no-samples' }
    $gpuAvail = @($samples | Where-Object { $_.gpu_avail }).Count -gt 0
    $cpuAvg = if($validCpu.Count){[double]($validCpu|Measure-Object -Average).Average}else{$null}
    $cpuMax = if($validCpu.Count){[double]($validCpu|Measure-Object -Maximum).Maximum}else{$null}
    $wsAvg = if($wsVals.Count){[double]($wsVals|Measure-Object -Average).Average}else{$null}
    $wsMax = if($wsVals.Count){[double]($wsVals|Measure-Object -Maximum).Maximum}else{$null}
    $privAvg = if($privVals.Count){[double]($privVals|Measure-Object -Average).Average}else{$null}
    $privMax = if($privVals.Count){[double]($privVals|Measure-Object -Maximum).Maximum}else{$null}
    $gDedAvg = if($gpuAvail -and $gDed.Count){[double]($gDed|Measure-Object -Average).Average}else{$null}
    $gDedMax = if($gpuAvail -and $gDed.Count){[double]($gDed|Measure-Object -Maximum).Maximum}else{$null}
    $gComAvg = if($gpuAvail -and $gCom.Count){[double]($gCom|Measure-Object -Average).Average}else{$null}
    $gComMax = if($gpuAvail -and $gCom.Count){[double]($gCom|Measure-Object -Maximum).Maximum}else{$null}
    $g3dAvg = if($gpuAvail -and $g3d.Count){[double]($g3d|Measure-Object -Average).Average}else{$null}
    $g3dMax = if($gpuAvail -and $g3d.Count){[double]($g3d|Measure-Object -Maximum).Maximum}else{$null}
    if (-not $gpuAvail) { $note += '; GPU perf counters unavailable or no matching PID samples' }
    return New-ResultRow -Player $Player -Binary $Exe -Status $status -Note $note -WallSeconds $wall -Samples $samples.Count `
      -CpuAvgPct $cpuAvg -CpuMaxPct $cpuMax `
      -WsAvgMb $wsAvg -WsMaxMb $wsMax `
      -PrivAvgMb $privAvg -PrivMaxMb $privMax `
      -GpuDedicatedAvgMb $gDedAvg -GpuDedicatedMaxMb $gDedMax `
      -GpuCommittedAvgMb $gComAvg -GpuCommittedMaxMb $gComMax `
      -Gpu3DAvgPct $g3dAvg -Gpu3DMaxPct $g3dMax `
      -PresentedFps $presentedFps -DroppedFrames $dropped -LateFrames $late -MetricsSource $MetricsSource
  } finally {
    if (-not $p.HasExited) { try { Stop-Process -Id $rootPid -Force -ErrorAction SilentlyContinue } catch {} }
  }
}

# --- main ---
if (-not (Test-Path $File)) { throw "Media file not found: $File" }

$mpv = $null
if (-not $SkipMpv) { $mpv = Find-Mpv }
$nova = Find-Nova

$rows = New-Object System.Collections.Generic.List[object]
$notes = New-Object System.Collections.Generic.List[string]
if ($nova.Note) { $notes.Add($nova.Note) }

$screenInfo = Get-TargetScreen
if ($screenInfo.Warning) { $notes.Add($screenInfo.Warning) }
$screen = $screenInfo.Screen
$notes.Add("target screen: $($screen.DeviceName) bounds=$($screen.Bounds.X),$($screen.Bounds.Y),$($screen.Bounds.Width),$($screen.Bounds.Height) primary=$($screen.Primary)")

# mpv baseline
if (-not $SkipMpv) {
  $pipeName = "nova-bench-mpv-$timestamp"
  $mpvArgs = @(
    '--no-config',
    '--hwdec=auto',
    '--interpolation',
    '--no-osc',
    '--quiet',
    "--end=$DurationSeconds",
    '--force-window=immediate',
    '--keep-open=no',
    '--pause=no',
    "--input-ipc-server=\\.\pipe\$pipeName",
    '--term-status-msg=STATUS fps=${estimated-vf-fps} drop=${frame-drop-count} vodelay=${vo-delayed-frame-count} t=${time-pos}',
    '--osd-level=0',
    "--geometry=${WindowWidth}x${WindowHeight}",
    $File
  )
  $stdout = Join-Path $OutDir "gpu-compare-$timestamp-mpv.stdout.log"
  $stderr = Join-Path $OutDir "gpu-compare-$timestamp-mpv.stderr.log"
  Write-Host "Running mpv baseline: $mpv"
  Write-Host "  args: $($mpvArgs -join ' ')"
  $row = Invoke-BenchRun -Player 'mpv' -Exe $mpv -ArgList $mpvArgs -MpvPipeName $pipeName -StdoutLog $stdout -StderrLog $stderr -MetricsSource 'Get-Process/Win32_Process + GPU Performance Counters + mpv IPC/log'
  $rows.Add($row) | Out-Null
  Write-Host "mpv done: status=$($row.status) wall=$($row.wall_duration_s)s cpu_avg=$($row.cpu_avg_pct)% ws_avg=$($row.working_set_avg_mb)MB"
}

# Nova/render_probe
if (-not $SkipNova) {
  if ($nova.Missing) {
    $notes.Add('Nova GPU player binary missing; mpv baseline only. Harness is prepared for nova-gpu-player.exe or render_probe.exe.')
    $rows.Add([pscustomobject]@{
      timestamp = (Get-Date).ToString('o')
      player = 'nova-gpu-player'
      binary = (Join-Path $RepoRoot 'target\release\nova-gpu-player.exe')
      file = $File
      display_target = $DisplayTarget
      duration_target_s = $DurationSeconds
      wall_duration_s = ''
      samples = 0
      cpu_avg_pct = ''
      cpu_max_pct = ''
      working_set_avg_mb = ''
      working_set_max_mb = ''
      private_avg_mb = ''
      private_max_mb = ''
      gpu_dedicated_avg_mb = ''
      gpu_dedicated_max_mb = ''
      gpu_committed_avg_mb = ''
      gpu_committed_max_mb = ''
      gpu_engine_3d_avg_pct = ''
      gpu_engine_3d_max_pct = ''
      presented_fps = ''
      dropped_frames = ''
      late_frames = ''
      metrics_source = 'N/A'
      status = 'missing-binary'
      note = $nova.Note
    }) | Out-Null
  } else {
    $novaArgs = @()
    $novaMetrics = 'Get-Process/Win32_Process + GPU Performance Counters'
    if ($nova.Kind -eq 'render_probe') {
      $novaArgs = @('--seconds', "$DurationSeconds", '--present-mode', 'fifo')
      $novaMetrics += '; render_probe stdout summary'
      $notes.Add('render_probe fallback renders synthetic YUV frames, not the media file; metrics are not directly comparable to mpv media playback.')
    } else {
      # nova-gpu-player: try common arg patterns; keep transparent. Preferred pattern: --file <path> --seconds <n>
      $novaArgs = @('--file', $File, '--seconds', "$DurationSeconds")
      $notes.Add('nova-gpu-player args assumed: --file <file> --seconds <n>; adjust if binary uses different CLI.')
    }
    $stdout = Join-Path $OutDir "gpu-compare-$timestamp-$($nova.Kind).stdout.log"
    $stderr = Join-Path $OutDir "gpu-compare-$timestamp-$($nova.Kind).stderr.log"
    Write-Host "Running $($nova.Kind): $($nova.Path)"
    Write-Host "  args: $($novaArgs -join ' ')"
    $row = Invoke-BenchRun -Player $nova.Kind -Exe $nova.Path -ArgList $novaArgs -MpvPipeName $null -StdoutLog $stdout -StderrLog $stderr -MetricsSource $novaMetrics
    # Parse render_probe summary if present
    if ($nova.Kind -eq 'render_probe' -and (Test-Path $stdout)) {
      $out = Get-Content $stdout -Raw -ErrorAction SilentlyContinue
      if ($out -match 'achieved:\s*([0-9.]+)\s*fps') { $row.presented_fps = [math]::Round([double]$Matches[1], 3) }
      if ($out -match 'late \(>[^\)]*\):\s*(\d+)') { $row.late_frames = [double]$Matches[1] }
      if ($out -match 'dropped \(missed refresh slots\):\s*(\d+)') { $row.dropped_frames = [double]$Matches[1] }
      $row.note += '; parsed render_probe summary'
    }
    $rows.Add($row) | Out-Null
    Write-Host "$($nova.Kind) done: status=$($row.status) wall=$($row.wall_duration_s)s cpu_avg=$($row.cpu_avg_pct)% ws_avg=$($row.working_set_avg_mb)MB"
  }
}

# stable schema order
$columns = @(
  'timestamp','player','binary','file','display_target','duration_target_s','wall_duration_s','samples',
  'cpu_avg_pct','cpu_max_pct','working_set_avg_mb','working_set_max_mb','private_avg_mb','private_max_mb',
  'gpu_dedicated_avg_mb','gpu_dedicated_max_mb','gpu_committed_avg_mb','gpu_committed_max_mb',
  'gpu_engine_3d_avg_pct','gpu_engine_3d_max_pct','presented_fps','dropped_frames','late_frames',
  'metrics_source','status','note'
)

$rows | Select-Object $columns | Export-Csv -Path $csvPath -NoTypeInformation -Encoding UTF8

$md = @()
$md += "# GPU Compare Benchmark"
$md += ""
$md += "- Generated: $(Get-Date -Format 'yyyy-MM-dd HH:mm:ss K')"
$md += "- File: ``$File``"
$md += "- Duration target: ${DurationSeconds}s"
$md += "- Display target: $DisplayTarget"
$md += "- Sample interval: ${SampleIntervalMs}ms"
$md += "- CSV: ``$csvPath``"
$md += ""
$md += "## Notes"
$md += ""
foreach ($n in $notes) { $md += "- $n" }
$md += "- CPU% is process-tree CPU seconds delta / wall delta / logical CPU count * 100."
$md += "- GPU metrics come from Windows GPU Performance Counters (Dedicated Usage, Total Committed, 3D engine utilization) filtered by process tree PID; unavailable values are blank/NA."
$md += "- mpv args include: --hwdec=auto --interpolation --no-osc --quiet (plus --no-config, --end, IPC, window geometry)."
$md += "- No display mode/refresh/resolution/HDR changes are made by this script."
$md += ""
$md += "## Results"
$md += ""
$header = '| ' + ($columns -join ' | ') + ' |'
$sep = '| ' + (($columns | ForEach-Object { '---' }) -join ' | ') + ' |'
$md += $header
$md += $sep
foreach ($r in $rows) {
  $vals = foreach ($c in $columns) {
    $v = $r.$c
    if ($null -eq $v) { '' } else { ([string]$v).Replace('|','\|').Replace("`n",' ') }
  }
  $md += '| ' + ($vals -join ' | ') + ' |'
}
$md += ""
$md += "## Raw logs"
$md += ""
Get-ChildItem $OutDir -Filter "gpu-compare-$timestamp*" | ForEach-Object { $md += "- ``$($_.FullName)``" }
$md | Set-Content -Path $mdPath -Encoding UTF8

Write-Host ""
Write-Host "CSV: $csvPath"
Write-Host "MD:  $mdPath"
$rows | Select-Object $columns | Format-Table -AutoSize

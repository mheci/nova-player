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
  [int]$SampleIntervalMs = 1000,
  [switch]$SkipNova,
  [switch]$SkipMpv,
  [switch]$BuildNova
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
  $screenList = @($screens | ForEach-Object {
    '{0} primary={1} bounds={2},{3},{4},{5}' -f $_.DeviceName,$_.Primary,$_.Bounds.X,$_.Bounds.Y,$_.Bounds.Width,$_.Bounds.Height
  })
  Write-Host "Detected screens:"
  foreach ($sl in $screenList) { Write-Host "  $sl" }

  $match = $null
  if ($DisplayTarget -eq 'DP-2') {
    # Explicit DP-2 mapping: secondary AOC, non-primary. Prefer known coords, then non-primary 1920x1080, then any non-primary.
    $match = $screens | Where-Object { -not $_.Primary -and $_.Bounds.X -eq 2560 -and $_.Bounds.Y -eq 217 -and $_.Bounds.Width -eq 1920 -and $_.Bounds.Height -eq 1080 } | Select-Object -First 1
    if (-not $match) {
      $match = $screens | Where-Object { -not $_.Primary -and $_.DeviceName -eq '\\.\DISPLAY1' } | Select-Object -First 1
    }
    if (-not $match) {
      $match = $screens | Where-Object { -not $_.Primary } | Select-Object -First 1
    }
    if (-not $match) {
      throw "DisplayTarget 'DP-2' requested but no non-primary screen found. Refusing to use primary. Screens: $($screenList -join '; ')"
    }
    if ($match.Primary) {
      throw "DisplayTarget 'DP-2' resolved to primary screen $($match.DeviceName). Refusing to use primary. Screens: $($screenList -join '; ')"
    }
  } else {
    $match = $screens | Where-Object { $_.DeviceName -like "*$DisplayTarget*" } | Select-Object -First 1
    if (-not $match) {
      throw "DisplayTarget '$DisplayTarget' not found. Screens: $($screenList -join '; ')"
    }
  }

  $chosen = '{0} primary={1} bounds={2},{3},{4},{5}' -f $match.DeviceName,$match.Primary,$match.Bounds.X,$match.Bounds.Y,$match.Bounds.Width,$match.Bounds.Height
  Write-Host "Chosen screen: $chosen"
  return @{ Screen = $match; Warning = $null; Chosen = $chosen }
}

$script:ProcTreeCache = @{}
function Get-ProcessTree {
  param([int]$RootPid)
  $now = [DateTime]::UtcNow
  $cacheKey = [string]$RootPid
  if ($script:ProcTreeCache.ContainsKey($cacheKey)) {
    $entry = $script:ProcTreeCache[$cacheKey]
    if (($now - $entry.At).TotalSeconds -lt 5) { return @($entry.Tree) }
  }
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
  $tree = @($set)
  $script:ProcTreeCache[$cacheKey] = @{ At = $now; Tree = $tree }
  return $tree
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

$script:GpuCounterCache = $null
$script:GpuCounterCacheAt = [DateTime]::MinValue
function Get-GpuCountersForPids {
  param([int[]]$Pids, [switch]$UseCache)
  $result = @{ DedicatedBytes = 0.0; CommittedBytes = 0.0; Engine3DPct = 0.0; EngineTotalPct = 0.0; Available = $false }
  if (-not $Pids -or $Pids.Count -eq 0) { return $result }
  $now = [DateTime]::UtcNow
  if ($UseCache -and $script:GpuCounterCache) {
    $cached = $script:GpuCounterCache
  } else {
    $cached = @{ Mem = @(); Eng = @(); Ok = $false }
    try { $cached.Mem = @((Get-Counter '\GPU Process Memory(*)\*' -ErrorAction Stop).CounterSamples); $cached.Ok = $true } catch {}
    try { $cached.Eng = @((Get-Counter '\GPU Engine(*)\Utilization Percentage' -ErrorAction Stop).CounterSamples); $cached.Ok = $true } catch {}
    $script:GpuCounterCache = $cached
    $script:GpuCounterCacheAt = $now
  }
  $pidSet = @{}
  foreach ($p in $Pids) { $pidSet[[string]$p] = $true }
  foreach ($s in $cached.Mem) {
    if ($s.Path -match 'pid_(\d+)') {
      $spid = $Matches[1]
      if ($pidSet.ContainsKey($spid)) {
        $result.Available = $true
        if ($s.Path -like '*Dedicated Usage*') { $result.DedicatedBytes += [double]$s.CookedValue }
        if ($s.Path -like '*Total Committed*') { $result.CommittedBytes += [double]$s.CookedValue }
      }
    }
  }
  foreach ($s in $cached.Eng) {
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
  $gpu = Get-GpuCountersForPids -Pids $tree -UseCache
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
  $props = @(
    @{k='TimePos'; n='time-pos'},
    @{k='EstimatedVfFps'; n='estimated-vf-fps'},
    @{k='FrameDropCount'; n='frame-drop-count'},
    @{k='MistimedFrameCount'; n='mistimed-frame-count'},
    @{k='VoDropFrameCount'; n='vo-drop-frame-count'},
    @{k='DecoderFrameDropCount'; n='decoder-frame-drop-count'},
    @{k='VoDelayedFrameCount'; n='vo-delayed-frame-count'}
  )
  $stats = @{}
  foreach ($p in $props) { $stats[$p.k] = $null; $stats[$p.k + 'Error'] = 'no-ipc-response' }
  try {
    $pipe = New-Object System.IO.Pipes.NamedPipeClientStream('.', $PipeName, [System.IO.Pipes.PipeDirection]::InOut)
    $pipe.Connect(1000)
    $writer = New-Object System.IO.StreamWriter($pipe)
    $reader = New-Object System.IO.StreamReader($pipe)
    $writer.AutoFlush = $true
    $reqIds = @{}
    foreach ($p in $props) {
      $script:MpvReqId++
      $rid = $script:MpvReqId
      $reqIds[[string]$rid] = $p.k
      $cmd = @{ command = @('get_property', $p.n); request_id = $rid } | ConvertTo-Json -Compress -Depth 5
      $writer.WriteLine($cmd)
    }
    $deadline = [DateTime]::UtcNow.AddMilliseconds(1500)
    $pending = $reqIds.Count
    while ([DateTime]::UtcNow -lt $deadline -and $pending -gt 0) {
      while ($pipe.DataAvailable) {
        $line = $reader.ReadLine()
        if (-not $line) { continue }
        try {
          $obj = $line | ConvertFrom-Json -ErrorAction Stop
          $ridKey = [string]$obj.request_id
          if ($reqIds.ContainsKey($ridKey)) {
            $k = $reqIds[$ridKey]
            if ($obj.error -eq 'success') { $stats[$k] = $obj.data; $stats[$k + 'Error'] = $null }
            else { $stats[$k + 'Error'] = [string]$obj.error }
            $reqIds.Remove($ridKey)
            $pending--
          }
        } catch {}
      }
      if ($pending -gt 0) { Start-Sleep -Milliseconds 20 }
    }
    $pipe.Dispose()
  } catch {
    foreach ($p in $props) { if ($null -eq $stats[$p.k]) { $stats[$p.k + 'Error'] = 'ipc-connect-failed' } }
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


function Get-NvidiaSmiSample {
  try {
    $out = & nvidia-smi --query-gpu=utilization.gpu,memory.used,memory.total --format=csv,noheader,nounits 2>$null
    if ($LASTEXITCODE -eq 0 -and $out) {
      $parts = ([string]$out).Split(',') | ForEach-Object { $_.Trim() }
      if ($parts.Count -ge 3) {
        return @{ util_pct = [double]$parts[0]; mem_used_mb = [double]$parts[1]; mem_total_mb = [double]$parts[2]; ok = $true }
      }
    }
  } catch {}
  return @{ util_pct = $null; mem_used_mb = $null; mem_total_mb = $null; ok = $false }
}
function Invoke-BenchRun {
  param(
    [string]$Player,
    [string]$Exe,
    [string[]]$ArgList,
    [string]$MpvPipeName = $null,
    [string]$MpvFile = $null,
    [string]$StdoutLog,
    [string]$StderrLog,
    [string]$MetricsSource,
    $Screen
  )
  $screen = $Screen
  $xOff = if ($WindowX -ge 0) { $WindowX } else { 40 + (Get-Random -Minimum 0 -Maximum 120) }
  $yOff = if ($WindowY -ge 0) { $WindowY } else { 40 + (Get-Random -Minimum 0 -Maximum 120) }

  $script:GpuCounterCache = $null
  $script:GpuCounterCacheAt = [DateTime]::MinValue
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
    $deadlineSec = [double]$DurationSeconds
    $playbackStarted = $false
    $playbackStartWall = $null

    # For mpv: load file via IPC and anchor sampling to playback start
    if ($MpvPipeName -and $MpvFile) {
      $loadOk = $false
      for ($tryI = 0; $tryI -lt 50 -and -not $loadOk; $tryI++) {
        $lr = Send-MpvCommand -PipeName $MpvPipeName -Command @{ command = @('loadfile', $MpvFile, 'replace') }
        if ($lr -and $lr.error -eq 'success') { $loadOk = $true } else { Start-Sleep -Milliseconds 200 }
      }
      if (-not $loadOk) { $note += '; mpv loadfile via IPC failed' }
      else { $note += '; mpv loadfile issued via IPC' }

      $waitDeadline = [DateTime]::UtcNow.AddSeconds(30)
      while ([DateTime]::UtcNow -lt $waitDeadline) {
        if ($p.HasExited) { $note += '; mpv exited before playback start'; break }
        $tp = Send-MpvCommand -PipeName $MpvPipeName -Command @{ command = @('get_property', 'time-pos') }
        $idle = Send-MpvCommand -PipeName $MpvPipeName -Command @{ command = @('get_property', 'core-idle') }
        $tpVal = if ($tp -and $tp.error -eq 'success') { Parse-NumberOrNull $tp.data } else { $null }
        $idleVal = if ($idle -and $idle.error -eq 'success') { [bool]$idle.data } else { $null }
        if ($null -ne $tpVal -and $tpVal -gt 0.5 -and $idleVal -eq $false) {
          $playbackStarted = $true
          $playbackStartWall = $sw.Elapsed.TotalSeconds
          $note += "; playback-anchor time-pos=$tpVal core-idle=$idleVal wall=$([math]::Round($playbackStartWall,3))s"
          break
        }
        Start-Sleep -Milliseconds 200
      }
      if (-not $playbackStarted -and -not $p.HasExited) { $note += '; playback anchor timeout (time-pos>0.5 && core-idle=false not reached)' }
    } else {
      $playbackStarted = $true
      $playbackStartWall = $sw.Elapsed.TotalSeconds
    }

    # baseline CPU sample (prime counters/cache)
    $baseM = $null
    if (-not $p.HasExited) { $baseM = Sample-ProcessMetrics -RootPid $rootPid }
    $prevCpu = if ($baseM) { $baseM.CpuSeconds } else { $null }
    $sampleStart = if ($playbackStartWall) { [double]$playbackStartWall } else { $sw.Elapsed.TotalSeconds }
    $prevT = $sampleStart
    $nextTick = $sampleStart + ([double]$SampleIntervalMs / 1000.0)
    $sampleDeadline = $sampleStart + $deadlineSec
    while ($sw.Elapsed.TotalSeconds -lt $sampleDeadline) {
      $sleepMs = [int][math]::Max(0, ($nextTick - $sw.Elapsed.TotalSeconds) * 1000)
      if ($sleepMs -gt 0) { Start-Sleep -Milliseconds $sleepMs }
      $now = $sw.Elapsed.TotalSeconds
      if ($now -gt $sampleDeadline + 0.5) { break }
      $procAlive = -not $p.HasExited
      $m = $null
      if ($procAlive) { $m = Sample-ProcessMetrics -RootPid $rootPid }
      $cpuPct = $null
      if ($procAlive -and $m -and $null -ne $prevCpu -and $null -ne $prevT) {
        $dt = $now - $prevT
        if ($dt -gt 0) {
          $rawCpu = (($m.CpuSeconds - $prevCpu) / $dt / $logical) * 100.0
          if ($rawCpu -ge 0) { $cpuPct = [double]$rawCpu } else { $cpuPct = $null } # never negative/garbage
        }
      }
      if ($procAlive -and $m) { $prevCpu = $m.CpuSeconds; $prevT = $now } else { $prevCpu = $null; $prevT = $now }
      if ($MpvPipeName -and $procAlive) { $lastMpvStats = Get-MpvStats -PipeName $MpvPipeName }
      $nv = Get-NvidiaSmiSample
      # Never count post-exit samples
      if ($procAlive) {
        $samples.Add([pscustomobject]@{
          t = [math]::Round(($now - $sampleStart),3)
          alive = $true
          cpu_pct = $cpuPct
          ws_mb = if ($m) { $m.WorkingSetBytes / 1MB } else { $null }
          priv_mb = if ($m) { $m.PrivateBytes / 1MB } else { $null }
          gpu_ded_mb = if ($m) { $m.GpuDedicatedBytes / 1MB } else { $null }
          gpu_com_mb = if ($m) { $m.GpuCommittedBytes / 1MB } else { $null }
          gpu3d_pct = if ($m) { $m.GpuEngine3DPct } else { $null }
          gpu_total_pct = if ($m) { $m.GpuEngineTotalPct } else { $null }
          gpu_avail = if ($m) { [bool]$m.GpuCountersAvailable } else { $false }
          nv_util_pct = $nv.util_pct
          nv_mem_used_mb = $nv.mem_used_mb
          pids = if ($m) { ($m.Pids -join ',') } else { '' }
        }) | Out-Null
      } else {
        $note += "; process exited during sampling at t=$([math]::Round(($now-$sampleStart),3))s"
        break
      }
      $nextTick += ([double]$SampleIntervalMs / 1000.0)
      if ($samples.Count -ge [int]([math]::Ceiling($deadlineSec * 1000.0 / $SampleIntervalMs))) { break }
    }
    $exitedEarly = $p.HasExited
    if ($MpvPipeName -and -not $p.HasExited) { $lastMpvStats = Get-MpvStats -PipeName $MpvPipeName }
    if ($MpvPipeName -and -not $p.HasExited) {
      try { Send-MpvCommand -PipeName $MpvPipeName -Command @{ command = @('quit') } | Out-Null } catch {}
      try { $p.WaitForExit(5000) | Out-Null } catch {}
    }
    if ($exitedEarly) { $note += "; process exited before deadline (wall=$([math]::Round($sw.Elapsed.TotalSeconds,3))s)" }

    if (-not $p.HasExited) {
      try { Stop-Process -Id $rootPid -Force -ErrorAction SilentlyContinue } catch {}
      try { $p.WaitForExit(5000) | Out-Null } catch {}
    } else {
      try { $p.WaitForExit(1000) | Out-Null } catch {}
    }
    $wall = $sw.Elapsed.TotalSeconds
    $aliveSamples = @($samples | Where-Object { $_.alive })
    $validCpu = @($samples | Where-Object { $_.alive -and $null -ne $_.cpu_pct } | ForEach-Object { [double]$_.cpu_pct })
    $wsVals = @($samples | Where-Object { $_.alive -and $null -ne $_.ws_mb } | ForEach-Object { [double]$_.ws_mb })
    $privVals = @($samples | Where-Object { $_.alive -and $null -ne $_.priv_mb } | ForEach-Object { [double]$_.priv_mb })
    $gDed = @($samples | Where-Object { $_.alive -and $_.gpu_avail -and $null -ne $_.gpu_ded_mb } | ForEach-Object { [double]$_.gpu_ded_mb })
    $gCom = @($samples | Where-Object { $_.alive -and $_.gpu_avail -and $null -ne $_.gpu_com_mb } | ForEach-Object { [double]$_.gpu_com_mb })
    $g3d = @($samples | Where-Object { $_.alive -and $_.gpu_avail -and $null -ne $_.gpu3d_pct } | ForEach-Object { [double]$_.gpu3d_pct })

    $timePos = $null; $presentedFps = $null; $dropped = $null; $late = $null
    $mpvMetricNote = ''
    if ($lastMpvStats) {
      $timePos = Parse-NumberOrNull $lastMpvStats.TimePos
      $presentedFps = Parse-NumberOrNull $lastMpvStats.EstimatedVfFps
      $dropped = Parse-NumberOrNull $lastMpvStats.FrameDropCount
      $late = Parse-NumberOrNull $lastMpvStats.MistimedFrameCount
      $voDrop = Parse-NumberOrNull $lastMpvStats.VoDropFrameCount
      $decoderDrop = Parse-NumberOrNull $lastMpvStats.DecoderFrameDropCount
      $voDelayed = Parse-NumberOrNull $lastMpvStats.VoDelayedFrameCount
      $parts = @()
      $parts += "time-pos=$(if($null -ne $timePos){$timePos}else{$lastMpvStats.TimePosError})"
      $parts += "estimated-vf-fps=$(if($null -ne $presentedFps){$presentedFps}else{$lastMpvStats.EstimatedVfFpsError})"
      $parts += "frame-drop-count=$(if($null -ne $dropped){$dropped}else{$lastMpvStats.FrameDropCountError})"
      $parts += "mistimed-frame-count=$(if($null -ne $late){$late}else{$lastMpvStats.MistimedFrameCountError})"
      $parts += "vo-drop-frame-count=$(if($null -ne $voDrop){$voDrop}else{$lastMpvStats.VoDropFrameCountError})"
      if ($null -ne $decoderDrop) { $parts += "decoder-frame-drop-count=$decoderDrop" }
      if ($null -ne $voDelayed) { $parts += "vo-delayed-frame-count=$voDelayed" }
      $mpvMetricNote = 'mpv-metrics: ' + ($parts -join ', ')
    } elseif ($Player -eq 'mpv') {
      $mpvMetricNote = 'mpv-metrics: IPC unavailable (no stats captured)'
    }

    # Fallback: parse mpv logs/status if IPC unavailable
    $statusLog = ''
    if (Test-Path $StdoutLog) { $statusLog += Get-Content $StdoutLog -Raw -ErrorAction SilentlyContinue }
    if (Test-Path $StderrLog) { $statusLog += "`n" + (Get-Content $StderrLog -Raw -ErrorAction SilentlyContinue) }
    if ($Player -eq 'mpv' -and $statusLog) {
      $statusLines = @([regex]::Matches($statusLog, 'STATUS[^

]*') | ForEach-Object { $_.Value })
      $lastStatus = if ($statusLines.Count -gt 0) { $statusLines[-1] } else { '' }
      if ($lastStatus) {
        if ($null -eq $timePos -and $lastStatus -match 't=([0-9.]+)') { $timePos = [double]$Matches[1]; $mpvMetricNote += '; status parsed time-pos' }
        if ($null -eq $presentedFps -and $lastStatus -match 'fps=([0-9.]+)') { $presentedFps = [double]$Matches[1]; $mpvMetricNote += '; status parsed fps' }
        if ($null -eq $dropped -and $lastStatus -match 'drop=([0-9]+)') { $dropped = [double]$Matches[1]; $mpvMetricNote += '; status parsed drop' }
        if ($null -eq $late -and $lastStatus -match 'mistimed=([0-9]+)') { $late = [double]$Matches[1]; $mpvMetricNote += '; status parsed mistimed' }
        if ($null -eq $voDrop -and $lastStatus -match 'vodrop=([0-9]+)') { $mpvMetricNote += "; status parsed vodrop=$($Matches[1])" }
      }
      if ($null -eq $dropped -and $statusLog -match 'Dropped:\s*(\d+)') { $dropped = [double]$Matches[1]; $mpvMetricNote += '; stderr parsed Dropped' }
    }
    if ($mpvMetricNote) { $note += '; ' + $mpvMetricNote }
    if ($Player -eq 'mpv') {
      if ($null -eq $timePos) { $note += '; time-pos unavailable: no IPC/log value' }
      if ($null -eq $presentedFps) { $note += '; presented_fps unavailable: no IPC/log value' }
      if ($null -eq $dropped) { $note += '; dropped_frames unavailable: no IPC/log value' }
      if ($null -eq $late) { $note += '; late_frames(mistimed-frame-count) unavailable: no IPC/log value' }
    }

    $status = if ($samples.Count -gt 0) { 'ok' } else { 'no-samples' }
    $gpuAvail = @($samples | Where-Object { $_.alive -and $_.gpu_avail }).Count -gt 0
    $cpuAvg = if($validCpu.Count){[double]($validCpu|Measure-Object -Average).Average}else{$null}
    $cpuMax = if($validCpu.Count){[double]($validCpu|Measure-Object -Maximum).Maximum}else{$null}
    $wsAvg = if($wsVals.Count){[double]($wsVals|Measure-Object -Average).Average}else{$null}
    $wsMax = if($wsVals.Count){[double]($wsVals|Measure-Object -Maximum).Maximum}else{$null}
    $privAvg = if($privVals.Count){[double]($privVals|Measure-Object -Average).Average}else{$null}
    $privMax = if($privVals.Count){[double]($privVals|Measure-Object -Maximum).Maximum}else{$null}
    $gDedAvg = if($gDed.Count){[double]($gDed|Measure-Object -Average).Average}else{$null}
    $gDedMax = if($gDed.Count){[double]($gDed|Measure-Object -Maximum).Maximum}else{$null}
    $gComAvg = if($gCom.Count){[double]($gCom|Measure-Object -Average).Average}else{$null}
    $gComMax = if($gCom.Count){[double]($gCom|Measure-Object -Maximum).Maximum}else{$null}
    $g3dAvg = if($g3d.Count){[double]($g3d|Measure-Object -Average).Average}else{$null}
    $g3dMax = if($g3d.Count){[double]($g3d|Measure-Object -Maximum).Maximum}else{$null}
    if (-not $gpuAvail) { $note += '; GPU perf counters unavailable or no matching PID samples' } else { $snapAt = if ($script:GpuCounterCacheAt -ne [DateTime]::MinValue) { $script:GpuCounterCacheAt.ToString('o') } else { 'unknown' }; $note += "; GPU perf counters snapshot@$snapAt reused across samples (per-tick Get-Counter too slow); nvidia-smi overall util/mem sampled per tick in raw samples" }
    $note += "; alive_samples=$($aliveSamples.Count)/$($samples.Count)"
    foreach ($samp in $samples) {
      $obj = [ordered]@{ player = $Player }
      foreach ($prop in $samp.PSObject.Properties) { $obj[$prop.Name] = $prop.Value }
      $script:RawSamples.Add([pscustomobject]$obj) | Out-Null
    }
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
$script:RawSamples = New-Object System.Collections.Generic.List[object]
if ($nova.Note) { $notes.Add($nova.Note) }

$screenInfo = Get-TargetScreen
if ($screenInfo.Warning) { $notes.Add($screenInfo.Warning) }
$screen = $screenInfo.Screen
$screenDesc = '{0} primary={1} bounds={2},{3},{4},{5}' -f $screen.DeviceName,$screen.Primary,$screen.Bounds.X,$screen.Bounds.Y,$screen.Bounds.Width,$screen.Bounds.Height
$notes.Add("target screen: $screenDesc")
Write-Host "Target screen: $screenDesc"

# mpv baseline
if (-not $SkipMpv) {
  $pipeName = "nova-bench-mpv-$timestamp"
  $mpvArgs = @(
    '--no-config',
    '--hwdec=auto',
    '--interpolation',
    '--no-osc',
    '--quiet',
    '--idle=yes',
    '--force-window=yes',
    '--keep-open=yes',
    '--pause=no',
    "--input-ipc-server=\\.\pipe\$pipeName",
    '--osd-level=0',
    '--term-status-msg=STATUS t=${time-pos} fps=${estimated-vf-fps} drop=${frame-drop-count} mistimed=${mistimed-frame-count} vodrop=${vo-drop-frame-count}',
    "--geometry=${WindowWidth}x${WindowHeight}"
  )
  $stdout = Join-Path $OutDir "gpu-compare-$timestamp-mpv.stdout.log"
  $stderr = Join-Path $OutDir "gpu-compare-$timestamp-mpv.stderr.log"
  Write-Host "Running mpv baseline: $mpv"
  Write-Host "  args: $($mpvArgs -join ' ') (file loaded via IPC after start)"
  $row = Invoke-BenchRun -Player 'mpv' -Exe $mpv -ArgList $mpvArgs -MpvPipeName $pipeName -MpvFile $File -StdoutLog $stdout -StderrLog $stderr -MetricsSource 'Get-Process/Win32_Process + nvidia-smi per-tick + GPU perf counters snapshot + mpv IPC (time-pos,estimated-vf-fps,frame-drop-count,mistimed-frame-count,vo-drop-frame-count)' -Screen $screen
  $rows.Add($row) | Out-Null
  Write-Host "mpv done: status=$($row.status) wall=$($row.wall_duration_s)s cpu_avg=$($row.cpu_avg_pct)% ws_avg=$($row.working_set_avg_mb)MB samples=$($row.samples)"
}

# Nova/render_probe
if (-not $SkipNova) {
  $novaCrate = Join-Path $RepoRoot 'crates\nova-gpu-player'
  $novaBuilt = $false
  if ($nova.Missing -and (Test-Path $novaCrate)) {
    $notes.Add("crates/nova-gpu-player exists")
    if ($BuildNova) {
      Write-Host "Building nova-gpu-player: cargo build --release -p nova-gpu-player"
      & cargo build --release -p nova-gpu-player
      if ($LASTEXITCODE -ne 0) { throw "cargo build --release -p nova-gpu-player failed with exit code $LASTEXITCODE" }
      $nova = Find-Nova
      $novaBuilt = $true
    } else {
      $notes.Add('crates/nova-gpu-player exists but -BuildNova not set; skipping build and reporting missing-binary')
    }
  }

  if ($nova.Missing) {
    $notes.Add('Nova GPU player binary missing; mpv baseline only. Harness is prepared for nova-gpu-player.exe or render_probe.exe.')
    $missingNote = $nova.Note
    if ((Test-Path $novaCrate) -and -not $BuildNova) { $missingNote += '; crates/nova-gpu-player exists, pass -BuildNova to build' }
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
      note = $missingNote
    }) | Out-Null
  } else {
    $novaArgs = @()
    $novaMetrics = 'Get-Process/Win32_Process + GPU Performance Counters'
    if ($nova.Kind -eq 'render_probe') {
      $novaArgs = @('--seconds', "$DurationSeconds", '--present-mode', 'fifo')
      $novaMetrics += '; render_probe stdout summary'
      $notes.Add('render_probe fallback renders synthetic YUV frames, not the media file; metrics are not directly comparable to mpv media playback.')
    } else {
      # nova-gpu-player: assumed CLI; adjust if binary uses different interface.
      $novaArgs = @('--file', $File, '--seconds', "$DurationSeconds")
      $notes.Add('nova-gpu-player args assumed: --file <file> --seconds <n>; adjust if binary uses different CLI.')
    }
    $stdout = Join-Path $OutDir "gpu-compare-$timestamp-$($nova.Kind).stdout.log"
    $stderr = Join-Path $OutDir "gpu-compare-$timestamp-$($nova.Kind).stderr.log"
    Write-Host "Running $($nova.Kind): $($nova.Path)"
    Write-Host "  args: $($novaArgs -join ' ')"
    $row = Invoke-BenchRun -Player $nova.Kind -Exe $nova.Path -ArgList $novaArgs -MpvPipeName $null -StdoutLog $stdout -StderrLog $stderr -MetricsSource $novaMetrics -Screen $screen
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


# Raw per-sample export (process-alive semantics)
$rawPath = Join-Path $OutDir "gpu-compare-$timestamp-raw-samples.csv"
if ($script:RawSamples -and $script:RawSamples.Count -gt 0) {
  $script:RawSamples | Export-Csv -Path $rawPath -NoTypeInformation -Encoding UTF8
  $notes.Add("raw samples: $rawPath")
}
# Assert schema integrity: no duplicate columns, header/row field count equal
$colCount = $columns.Count
$uniqueCols = @($columns | Select-Object -Unique)
if ($uniqueCols.Count -ne $colCount) { throw "CSV schema has duplicate columns: $($columns -join ',')" }
foreach ($r in $rows) {
  $vals = @($columns | ForEach-Object { $r.$_ })
  if ($vals.Count -ne $colCount) { throw "CSV row field count mismatch for player=$($r.player): got $($vals.Count) expected $colCount" }
}
$rows | Select-Object $columns | Export-Csv -Path $csvPath -NoTypeInformation -Encoding UTF8
# Verify written CSV header count
$writtenHeader = (Get-Content -Path $csvPath -TotalCount 1)
$writtenCols = @($writtenHeader -split ',')
if ($writtenCols.Count -ne $colCount) { throw "Written CSV header count mismatch: got $($writtenCols.Count) expected $colCount" }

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

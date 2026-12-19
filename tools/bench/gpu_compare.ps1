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
  [switch]$BuildNova,
  [int]$Runs = 1
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Resolve-RepoRoot {
  return (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
}

function Assert-SafeLocalMediaPath {
  param([string]$Candidate)
  if ([string]::IsNullOrWhiteSpace($Candidate)) {
    throw 'Media file path must not be empty.'
  }
  $trimmed = $Candidate.Trim()
  # Reject UNC shares, device paths, and remote URI schemes before touching the filesystem
  # so a benchmark run cannot initiate SMB/NTLM authentication to a remote host.
  if ($trimmed -match '^(\\\\|//)' -or $trimmed -match '^[a-zA-Z][a-zA-Z0-9+.-]*://') {
    throw "Refusing UNC or remote media path in local benchmark harness: $Candidate"
  }
  if (-not (Test-Path -LiteralPath $trimmed -PathType Leaf)) {
    throw "Media file not found: $Candidate"
  }
  $resolved = (Resolve-Path -LiteralPath $trimmed).ProviderPath
  if ($resolved -match '^(\\\\|//)') {
    throw "Resolved media path points to a UNC/network share; refusing: $resolved"
  }
  $root = [System.IO.Path]::GetPathRoot($resolved)
  if ($root) {
    try {
      $drive = New-Object System.IO.DriveInfo($root)
      if ($drive.DriveType -eq [System.IO.DriveType]::Network) {
        throw "Refusing mapped network drive media path: $resolved"
      }
    } catch [System.ArgumentException] {
      throw "Refusing non-local drive root '$root' for media path: $resolved"
    }
  }
  return $resolved
}

$RepoRoot = Resolve-RepoRoot
if (-not $OutDir) { $OutDir = Join-Path $RepoRoot 'artifacts\bench' }
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

# Sub-second + PID run stamp prevents artifact/pipe collisions across rapid or concurrent starts.
$timestamp = '{0}-{1}' -f (Get-Date -Format 'yyyyMMdd-HHmmss-fff'), $PID
$csvPath = Join-Path $OutDir "gpu-compare-$timestamp.csv"
$mdPath = Join-Path $OutDir "gpu-compare-$timestamp.md"

function Find-Mpv {
  if ($MpvExe) {
    if (-not (Test-Path -LiteralPath $MpvExe -PathType Leaf)) {
      throw "MpvExe not found: $MpvExe"
    }
    return (Resolve-Path -LiteralPath $MpvExe).ProviderPath
  }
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
  foreach ($c in $candidates) { if ($c -and (Test-Path -LiteralPath $c -PathType Leaf)) { return $c } }
  throw 'mpv executable not found. Pass -MpvExe.'
}

function Find-Nova {
  if ($NovaExe) {
    if (-not (Test-Path -LiteralPath $NovaExe -PathType Leaf)) {
      throw "NovaExe not found: $NovaExe"
    }
    $resolved = (Resolve-Path -LiteralPath $NovaExe).ProviderPath
    $leaf = [System.IO.Path]::GetFileNameWithoutExtension($resolved).ToLowerInvariant()
    if ($leaf -eq 'nova-player' -or $leaf -eq 'nova-player-gpui') {
      throw "NovaExe '$resolved' is the interactive GPUI shell, which does not accept headless benchmark flags (--seconds/--width). Build or pass target\release\gpu_player.exe (-BuildNova)."
    }
    $kind = if ($leaf -eq 'render_probe') { 'render_probe' } elseif ($leaf -eq 'gpu_player') { 'gpu_player' } else { 'nova-gpu-player' }
    return @{ Path = $resolved; Kind = $kind; Missing = $false; Note = $null }
  }
  $candidates = @(
    @{ p = (Join-Path $RepoRoot 'target\release\gpu_player.exe'); k = 'gpu_player' },
    @{ p = (Join-Path $RepoRoot 'target\release\nova-gpu-player.exe'); k = 'nova-gpu-player' },
    @{ p = (Join-Path $RepoRoot 'target\release\render_probe.exe'); k = 'render_probe' }
  )
  foreach ($c in $candidates) {
    if (Test-Path -LiteralPath $c.p -PathType Leaf) {
      $n = if ($c.k -eq 'gpu_player') {
        'nova-gpu-player bin gpu_player (persistent GPU surface)'
      } elseif ($c.k -eq 'render_probe') {
        'gpu_player.exe missing; used render_probe synthetic fallback'
      } else {
        $null
      }
      return @{ Path = (Resolve-Path -LiteralPath $c.p).ProviderPath; Kind = $c.k; Missing = $false; Note = $n }
    }
  }
  $gpuiBin = Join-Path $RepoRoot 'target\release\nova-player.exe'
  $missingMsg = if (Test-Path -LiteralPath $gpuiBin -PathType Leaf) {
    'target/release/gpu_player.exe (and render_probe.exe) not found; target/release/nova-player.exe is the interactive GPUI shell (pass -BuildNova to build gpu_player.exe)'
  } else {
    'target/release/gpu_player.exe, nova-gpu-player.exe and render_probe.exe not found (pass -BuildNova to build gpu_player.exe)'
  }
  return @{ Path = $null; Kind = 'gpu_player'; Missing = $true; Note = $missingMsg }
}

Add-Type -AssemblyName System.Windows.Forms
if (-not ('Win32Bench' -as [type])) {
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
}

function Get-TargetScreen {
  $screens = [System.Windows.Forms.Screen]::AllScreens
  $screenList = @($screens | ForEach-Object {
    '{0} primary={1} bounds={2},{3},{4},{5}' -f $_.DeviceName,$_.Primary,$_.Bounds.X,$_.Bounds.Y,$_.Bounds.Width,$_.Bounds.Height
  })
  Write-Host 'Detected screens:'
  foreach ($sl in $screenList) { Write-Host "  $sl" }

  $match = $null
  if ($DisplayTarget -eq 'DP-2') {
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
  param([int]$RootPid, [switch]$NoCache)
  $now = [DateTime]::UtcNow
  $cacheKey = [string]$RootPid
  if (-not $NoCache -and $script:ProcTreeCache.ContainsKey($cacheKey)) {
    $entry = $script:ProcTreeCache[$cacheKey]
    if (($now - $entry.At).TotalSeconds -lt 2) { return @($entry.Tree) }
  }
  try {
    $all = @(Get-CimInstance Win32_Process -ErrorAction Stop | Select-Object ProcessId,ParentProcessId)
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
  } catch {
    # Degrade gracefully to root PID when WMI/CIM is unavailable rather than aborting the run.
    return @($RootPid)
  }
}

function Stop-ProcessTree {
  param([int]$RootPid)
  $pids = @(Get-ProcessTree -RootPid $RootPid -NoCache)
  # Terminate children first, then root.
  [array]::Reverse($pids)
  foreach ($procId in $pids) {
    try { Stop-Process -Id $procId -Force -ErrorAction SilentlyContinue } catch {}
  }
  foreach ($procId in $pids) {
    try {
      $pr = Get-Process -Id $procId -ErrorAction SilentlyContinue
      if ($pr) { [void]$pr.WaitForExit(2000) }
    } catch {}
  }
}

function Get-MainWindowHandle {
  param([int]$TargetProcId, $Process = $null, [int]$TimeoutMs = 15000)
  $sw = [Diagnostics.Stopwatch]::StartNew()
  while ($sw.ElapsedMilliseconds -lt $TimeoutMs) {
    if ($Process -and $Process.HasExited) { break }
    if (-not $Process -and -not (Get-Process -Id $TargetProcId -ErrorAction SilentlyContinue)) { break }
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
  if ($Handle -eq [IntPtr]::Zero) {
    return @{ Moved = $false; X = 0; Y = 0; W = $W; H = $H }
  }
  $clampedW = [Math]::Max(64, [Math]::Min($W, $Screen.Bounds.Width))
  $clampedH = [Math]::Max(64, [Math]::Min($H, $Screen.Bounds.Height))
  $maxXOff = [Math]::Max(0, $Screen.Bounds.Width - $clampedW)
  $maxYOff = [Math]::Max(0, $Screen.Bounds.Height - $clampedH)
  $clampedXOff = [Math]::Max(0, [Math]::Min($XOff, $maxXOff))
  $clampedYOff = [Math]::Max(0, [Math]::Min($YOff, $maxYOff))
  $x = $Screen.Bounds.X + $clampedXOff
  $y = $Screen.Bounds.Y + $clampedYOff
  $ok = [Win32Bench]::SetWindowPos(
    $Handle,
    [Win32Bench]::HWND_TOP,
    $x,
    $y,
    $clampedW,
    $clampedH,
    [Win32Bench]::SWP_NOZORDER -bor [Win32Bench]::SWP_SHOWWINDOW
  )
  return @{ Moved = [bool]$ok; XOff = $clampedXOff; YOff = $clampedYOff; W = $clampedW; H = $clampedH }
}

function Start-GpuSnapshotJob {
  param([int]$RootPid, [string]$Path, [double]$Seconds)
  return Start-Job -ScriptBlock {
    param($Root, $OutPath, $TotalSeconds)
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.Elapsed.TotalSeconds -lt $TotalSeconds) {
      $pidSet = @{}
      $pidSet[[string]$Root] = $true
      try {
        $all = @(Get-CimInstance Win32_Process -ErrorAction Stop | Select-Object ProcessId,ParentProcessId)
        $queue = New-Object 'System.Collections.Generic.Queue[int]'
        $queue.Enqueue([int]$Root)
        $visited = New-Object 'System.Collections.Generic.HashSet[int]'
        while ($queue.Count -gt 0) {
          $cur = $queue.Dequeue()
          if ($visited.Add($cur)) {
            $pidSet[[string]$cur] = $true
            foreach ($ch in $all | Where-Object { $_.ParentProcessId -eq $cur }) {
              $queue.Enqueue([int]$ch.ProcessId)
            }
          }
        }
      } catch {}

      $ded = 0.0; $com = 0.0; $e3 = 0.0; $eTot = 0.0
      $memOk = $false; $engOk = $false
      try {
        $mem = @((Get-Counter '\GPU Process Memory(*)\*' -ErrorAction Stop).CounterSamples)
        foreach ($s in $mem) {
          if ($s.Path -match 'pid_(\d+)' -and $pidSet.ContainsKey($Matches[1])) {
            $memOk = $true
            if ($s.Path -like '*Dedicated Usage*') { $ded += [double]$s.CookedValue }
            if ($s.Path -like '*Total Committed*') { $com += [double]$s.CookedValue }
          }
        }
      } catch {}
      try {
        $eng = @((Get-Counter '\GPU Engine(*)\Utilization Percentage' -ErrorAction Stop).CounterSamples)
        foreach ($s in $eng) {
          if ($s.Path -match 'pid_(\d+)' -and $pidSet.ContainsKey($Matches[1])) {
            $engOk = $true
            $val = [double]$s.CookedValue
            $eTot += $val
            if ($s.Path -match 'engtype_3D') { $e3 += $val }
          }
        }
      } catch {}
      $snap = [ordered]@{
        timestamp = (Get-Date).ToString('o')
        dedicated_bytes = $ded
        committed_bytes = $com
        engine3d_pct = $e3
        engine_total_pct = $eTot
        mem_available = $memOk
        engine_available = $engOk
      }
      $snap | ConvertTo-Json -Compress | Set-Content -Path $OutPath -Encoding UTF8
      Start-Sleep -Seconds 2
    }
  } -ArgumentList @($RootPid, $Path, $Seconds)
}

$script:GpuSnapshotFile = $null
function Get-GpuCountersForPids {
  param([int[]]$Pids)
  $result = @{
    DedicatedBytes = 0.0
    CommittedBytes = 0.0
    Engine3DPct = 0.0
    EngineTotalPct = 0.0
    MemAvailable = $false
    EngineAvailable = $false
  }
  if (-not $Pids -or $Pids.Count -eq 0) { return $result }
  if ($script:GpuSnapshotFile -and (Test-Path -LiteralPath $script:GpuSnapshotFile)) {
    try {
      $snap = Get-Content -LiteralPath $script:GpuSnapshotFile -Raw -ErrorAction Stop | ConvertFrom-Json
      $age = ((Get-Date) - [datetime]$snap.timestamp).TotalSeconds
      if ($age -le 6) {
        if ($snap.mem_available) {
          $result.DedicatedBytes = [double]$snap.dedicated_bytes
          $result.CommittedBytes = [double]$snap.committed_bytes
          $result.MemAvailable = $true
        }
        if ($snap.engine_available) {
          $result.Engine3DPct = [double]$snap.engine3d_pct
          $result.EngineTotalPct = [double]$snap.engine_total_pct
          $result.EngineAvailable = $true
        }
      }
    } catch {}
  }
  return $result
}

function Sample-ProcessMetrics {
  param([int]$RootPid, [hashtable]$PidCpuHistory)
  $tree = @(Get-ProcessTree -RootPid $RootPid)
  $procs = @()
  foreach ($procId in $tree) {
    try { $procs += Get-Process -Id $procId -ErrorAction Stop } catch {}
  }
  $ws = 0.0; $priv = 0.0
  foreach ($p in $procs) {
    try { $ws += [double]$p.WorkingSet64 } catch {}
    try { $priv += [double]$p.PrivateMemorySize64 } catch {}
    try {
      $cpuVal = $p.CPU
      if ($null -ne $cpuVal) {
        $PidCpuHistory[[int]$p.Id] = [double]$cpuVal
      }
    } catch {}
  }
  $cumCpu = 0.0
  foreach ($val in $PidCpuHistory.Values) {
    $cumCpu += [double]$val
  }
  $gpu = Get-GpuCountersForPids -Pids $tree
  return @{
    Pids = $tree
    CpuSeconds = $cumCpu
    WorkingSetBytes = $ws
    PrivateBytes = $priv
    GpuDedicatedBytes = $gpu.DedicatedBytes
    GpuCommittedBytes = $gpu.CommittedBytes
    GpuEngine3DPct = $gpu.Engine3DPct
    GpuEngineTotalPct = $gpu.EngineTotalPct
    GpuMemAvailable = [bool]$gpu.MemAvailable
    GpuEngineAvailable = [bool]$gpu.EngineAvailable
  }
}

$script:MpvReqId = 0
$script:MpvClient = $null

function Connect-MpvIpc {
  param([string]$PipeName, [int]$TimeoutMs = 15000)
  $deadline = [DateTime]::UtcNow.AddMilliseconds($TimeoutMs)
  while ([DateTime]::UtcNow -lt $deadline) {
    $client = $null
    try {
      $remaining = [int][math]::Max(50, [math]::Min(500, ($deadline - [DateTime]::UtcNow).TotalMilliseconds))
      $client = New-Object System.IO.Pipes.NamedPipeClientStream('.', $PipeName, [System.IO.Pipes.PipeDirection]::InOut)
      $client.Connect($remaining)
      $writer = New-Object System.IO.StreamWriter($client)
      $writer.AutoFlush = $true
      $reader = New-Object System.IO.StreamReader($client)
      $script:MpvClient = @{ Client = $client; Writer = $writer; Reader = $reader; Pipe = $PipeName }
      return $true
    } catch {
      if ($client) { try { $client.Dispose() } catch {} }
      if ([DateTime]::UtcNow.AddMilliseconds(100) -lt $deadline) {
        Start-Sleep -Milliseconds 100
      } else {
        break
      }
    }
  }
  return $false
}

function Disconnect-MpvIpc {
  if ($script:MpvClient) {
    try { $script:MpvClient.Client.Dispose() } catch {}
    $script:MpvClient = $null
  }
}

function Send-MpvCommand {
  param([string]$PipeName, [object]$Command, [int]$TimeoutMs = 1500, [int]$ConnectTimeoutMs = 1000)
  if (-not $script:MpvClient -or $script:MpvClient.Pipe -ne $PipeName) {
    if (-not (Connect-MpvIpc -PipeName $PipeName -TimeoutMs $ConnectTimeoutMs)) { return $null }
  }
  try {
    $script:MpvReqId++
    $rid = $script:MpvReqId
    $cmd = @{}
    foreach ($k in $Command.Keys) { $cmd[$k] = $Command[$k] }
    $cmd['request_id'] = $rid
    $script:MpvClient.Writer.WriteLine(($cmd | ConvertTo-Json -Compress -Depth 5))
    $deadline = [DateTime]::UtcNow.AddMilliseconds($TimeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
      $remaining = [int][math]::Max(1, ($deadline - [DateTime]::UtcNow).TotalMilliseconds)
      $task = $script:MpvClient.Reader.ReadLineAsync()
      if (-not $task.Wait($remaining)) { break }
      $line = $task.Result
      if (-not $line) { continue }
      try { $obj = $line | ConvertFrom-Json -ErrorAction Stop } catch { continue }
      if ($obj.PSObject.Properties['request_id'] -and [int]$obj.request_id -eq $rid) { return $obj }
    }
  } catch {
    Disconnect-MpvIpc
  }
  return $null
}

function Get-MpvStats {
  param([string]$PipeName, [int]$MaxPollMs = 450)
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
  if (-not $script:MpvClient -or $script:MpvClient.Pipe -ne $PipeName) {
    if (-not (Connect-MpvIpc -PipeName $PipeName -TimeoutMs 250)) {
      foreach ($p in $props) { $stats[$p.k + 'Error'] = 'ipc-connect-failed' }
      return $stats
    }
  }
  try {
    $reqIds = @{}
    foreach ($p in $props) {
      $script:MpvReqId++
      $rid = $script:MpvReqId
      $reqIds[[string]$rid] = $p.k
      $cmd = @{ command = @('get_property', $p.n); request_id = $rid } | ConvertTo-Json -Compress -Depth 5
      $script:MpvClient.Writer.WriteLine($cmd)
    }
    $deadline = [DateTime]::UtcNow.AddMilliseconds($MaxPollMs)
    $pending = $reqIds.Count
    while ($pending -gt 0 -and [DateTime]::UtcNow -lt $deadline) {
      $remaining = [int][math]::Max(1, ($deadline - [DateTime]::UtcNow).TotalMilliseconds)
      $task = $script:MpvClient.Reader.ReadLineAsync()
      if (-not $task.Wait($remaining)) { break }
      $line = $task.Result
      if (-not $line) { continue }
      try { $obj = $line | ConvertFrom-Json -ErrorAction Stop } catch { continue }
      if (-not $obj.PSObject.Properties['request_id']) { continue }
      $ridKey = [string]$obj.request_id
      if ($reqIds.ContainsKey($ridKey)) {
        $k = $reqIds[$ridKey]
        if ($obj.error -eq 'success') { $stats[$k] = $obj.data; $stats[$k + 'Error'] = $null }
        else { $stats[$k + 'Error'] = [string]$obj.error }
        $reqIds.Remove($ridKey)
        $pending--
      }
    }
  } catch {
    Disconnect-MpvIpc
    foreach ($p in $props) { if ($null -eq $stats[$p.k]) { $stats[$p.k + 'Error'] = 'ipc-read-failed' } }
  }
  return $stats
}

function Merge-MpvStats {
  param($Previous, $Current)
  if (-not $Previous) { return $Current }
  if (-not $Current) { return $Previous }
  $merged = @{}
  foreach ($k in $Previous.Keys) { $merged[$k] = $Previous[$k] }
  foreach ($k in $Current.Keys) {
    if ($k -like '*Error') {
      $baseKey = $k.Substring(0, $k.Length - 5)
      if ($null -ne $Current[$baseKey] -or $null -eq $merged[$baseKey]) {
        $merged[$k] = $Current[$k]
      }
    } elseif ($null -ne $Current[$k]) {
      $merged[$k] = $Current[$k]
      $merged[$k + 'Error'] = $null
    }
  }
  return $merged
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
  if ($null -eq $v) { return '' }
  if ($v -is [string] -and [string]::IsNullOrWhiteSpace($v)) { return '' }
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
      $firstLine = @($out)[0]
      $parts = ([string]$firstLine).Split(',') | ForEach-Object { $_.Trim() }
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
    $Screen,
    [int]$RunIndex = 1
  )
  $screen = $Screen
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
  $killedByHarness = $false
  $script:GpuSnapshotFile = Join-Path (Split-Path -Parent $StdoutLog) ("gpu-snapshot-$timestamp-$Player-r$RunIndex.json")
  $gpuJob = Start-GpuSnapshotJob -RootPid $rootPid -Path $script:GpuSnapshotFile -Seconds ($DurationSeconds + 15)
  try {
    $ipcOk = $false
    if ($MpvPipeName) {
      $ipcOk = Connect-MpvIpc -PipeName $MpvPipeName -TimeoutMs 10000
    }
    Start-Sleep -Milliseconds 500
    $hwnd = Get-MainWindowHandle -TargetProcId $rootPid -Process $p -TimeoutMs 15000
    if ($hwnd -ne [IntPtr]::Zero) {
      $moveRes = Move-WindowToScreen -Handle $hwnd -Screen $screen -XOff $xOff -YOff $yOff -W $WindowWidth -H $WindowHeight
      if ($moveRes.Moved) {
        $note = "window moved to $($screen.DeviceName)+$($moveRes.XOff)+$($moveRes.YOff) $($moveRes.W)x$($moveRes.H)"
      } else {
        $note = "window move failed (SetWindowPos returned false) for $($screen.DeviceName)"
      }
    } else {
      $note = "no main window found for pid $rootPid; sampling process tree only"
    }
    if ($MpvPipeName) {
      if ($ipcOk) { $note += '; mpv IPC connected' }
      else { $note += '; mpv IPC CONNECT FAILED' }
    }

    $logical = [Math]::Max(1, [Environment]::ProcessorCount)
    $samples = New-Object System.Collections.Generic.List[object]
    $pidCpuHistory = @{}
    $prevCpu = $null
    $prevT = $null
    $lastMpvStats = $null
    $deadlineSec = [double]$DurationSeconds
    $playbackStarted = $false
    $playbackStartWall = $null

    if ($MpvPipeName -and $MpvFile) {
      $loadOk = $false
      for ($tryI = 0; $tryI -lt 30 -and -not $loadOk -and -not $p.HasExited; $tryI++) {
        $lr = Send-MpvCommand -PipeName $MpvPipeName -Command @{ command = @('loadfile', $MpvFile, 'replace') } -TimeoutMs 1000 -ConnectTimeoutMs 400
        if ($lr -and $lr.error -eq 'success') { $loadOk = $true } else { Start-Sleep -Milliseconds 200 }
      }
      if (-not $loadOk) { $note += '; mpv loadfile via IPC failed' }
      else { $note += '; mpv loadfile issued via IPC' }

      $waitDeadline = [DateTime]::UtcNow.AddSeconds(25)
      while ([DateTime]::UtcNow -lt $waitDeadline) {
        if ($p.HasExited) { $note += '; mpv exited before playback start'; break }
        $tp = Send-MpvCommand -PipeName $MpvPipeName -Command @{ command = @('get_property', 'time-pos') } -TimeoutMs 600 -ConnectTimeoutMs 300
        $idle = Send-MpvCommand -PipeName $MpvPipeName -Command @{ command = @('get_property', 'core-idle') } -TimeoutMs 600 -ConnectTimeoutMs 300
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
      if (-not $playbackStarted -and -not $p.HasExited) {
        $note += '; playback anchor timeout (time-pos>0.5 && core-idle=false not reached)'
      }
    } else {
      $playbackStarted = $true
      $playbackStartWall = $sw.Elapsed.TotalSeconds
    }

    $baseM = $null
    if (-not $p.HasExited) { $baseM = Sample-ProcessMetrics -RootPid $rootPid -PidCpuHistory $pidCpuHistory }
    $prevCpu = if ($baseM) { $baseM.CpuSeconds } else { $null }
    $sampleStart = if ($null -ne $playbackStartWall) { [double]$playbackStartWall } else { $sw.Elapsed.TotalSeconds }
    $prevT = $sampleStart
    $nextTick = $sampleStart + ([double]$SampleIntervalMs / 1000.0)
    $sampleDeadline = $sampleStart + $deadlineSec
    $expectedSamples = [Math]::Max(1, [int][Math]::Ceiling($deadlineSec * 1000.0 / $SampleIntervalMs))

    while ($sw.Elapsed.TotalSeconds -lt $sampleDeadline) {
      $sleepMs = [int][math]::Max(0, ($nextTick - $sw.Elapsed.TotalSeconds) * 1000)
      if ($sleepMs -gt 0) { Start-Sleep -Milliseconds $sleepMs }
      $now = $sw.Elapsed.TotalSeconds
      if ($now -gt $sampleDeadline + 0.5) { break }
      $procAlive = -not $p.HasExited
      $m = $null
      if ($procAlive) { $m = Sample-ProcessMetrics -RootPid $rootPid -PidCpuHistory $pidCpuHistory }
      $cpuPct = $null
      if ($procAlive -and $m -and $null -ne $prevCpu -and $null -ne $prevT) {
        $dt = $now - $prevT
        if ($dt -gt 0) {
          $rawCpu = (($m.CpuSeconds - $prevCpu) / $dt / $logical) * 100.0
          if ($rawCpu -ge 0) { $cpuPct = [double]$rawCpu }
        }
      }
      if ($procAlive -and $m) { $prevCpu = $m.CpuSeconds; $prevT = $now } else { $prevCpu = $null; $prevT = $now }
      if ($MpvPipeName -and $procAlive) {
        $curStats = Get-MpvStats -PipeName $MpvPipeName -MaxPollMs 450
        $lastMpvStats = Merge-MpvStats -Previous $lastMpvStats -Current $curStats
      }
      $nv = Get-NvidiaSmiSample
      if ($procAlive) {
        $samples.Add([pscustomobject]@{
          t = [math]::Round(($now - $sampleStart),3)
          alive = $true
          cpu_pct = $cpuPct
          ws_mb = if ($m) { $m.WorkingSetBytes / 1MB } else { $null }
          priv_mb = if ($m) { $m.PrivateBytes / 1MB } else { $null }
          gpu_ded_mb = if ($m -and $m.GpuMemAvailable) { $m.GpuDedicatedBytes / 1MB } else { $null }
          gpu_com_mb = if ($m -and $m.GpuMemAvailable) { $m.GpuCommittedBytes / 1MB } else { $null }
          gpu3d_pct = if ($m -and $m.GpuEngineAvailable) { $m.GpuEngine3DPct } else { $null }
          gpu_total_pct = if ($m -and $m.GpuEngineAvailable) { $m.GpuEngineTotalPct } else { $null }
          gpu_mem_avail = if ($m) { [bool]$m.GpuMemAvailable } else { $false }
          gpu_eng_avail = if ($m) { [bool]$m.GpuEngineAvailable } else { $false }
          gpu_avail = if ($m) { [bool]($m.GpuMemAvailable -or $m.GpuEngineAvailable) } else { $false }
          nv_util_pct = $nv.util_pct
          nv_mem_used_mb = $nv.mem_used_mb
          pids = if ($m) { ($m.Pids -join ',') } else { '' }
        }) | Out-Null
      } else {
        $note += "; process exited during sampling at t=$([math]::Round(($now-$sampleStart),3))s"
        break
      }
      $nextTick += ([double]$SampleIntervalMs / 1000.0)
      if ($samples.Count -ge $expectedSamples) { break }
    }

    $exitedEarly = ($p.HasExited -and $samples.Count -lt $expectedSamples)
    if ($MpvPipeName -and -not $p.HasExited) {
      $curStats = Get-MpvStats -PipeName $MpvPipeName -MaxPollMs 450
      $lastMpvStats = Merge-MpvStats -Previous $lastMpvStats -Current $curStats
      try { Send-MpvCommand -PipeName $MpvPipeName -Command @{ command = @('quit') } -TimeoutMs 800 -ConnectTimeoutMs 250 | Out-Null } catch {}
      $killedByHarness = $true
      try { [void]$p.WaitForExit(5000) } catch {}
    } elseif (-not $MpvPipeName -and -not $p.HasExited) {
      # Allow self-terminating targets (--seconds N) a brief grace window to flush their stdout summary.
      try { [void]$p.WaitForExit(4000) } catch {}
    }
    if ($exitedEarly) { $note += "; process exited before deadline (wall=$([math]::Round($sw.Elapsed.TotalSeconds,3))s)" }

    if (-not $p.HasExited) {
      $killedByHarness = $true
      Stop-ProcessTree -RootPid $rootPid
    } else {
      try { [void]$p.WaitForExit(1000) } catch {}
    }
    $exitCode = try { if ($p.HasExited) { [int]$p.ExitCode } else { $null } } catch { $null }
    $wall = $sw.Elapsed.TotalSeconds

    $aliveSamples = @($samples | Where-Object { $_.alive })
    $validCpu = @($samples | Where-Object { $_.alive -and $null -ne $_.cpu_pct } | ForEach-Object { [double]$_.cpu_pct })
    $wsVals = @($samples | Where-Object { $_.alive -and $null -ne $_.ws_mb } | ForEach-Object { [double]$_.ws_mb })
    $privVals = @($samples | Where-Object { $_.alive -and $null -ne $_.priv_mb } | ForEach-Object { [double]$_.priv_mb })
    $gDed = @($samples | Where-Object { $_.alive -and $_.gpu_mem_avail -and $null -ne $_.gpu_ded_mb } | ForEach-Object { [double]$_.gpu_ded_mb })
    $gCom = @($samples | Where-Object { $_.alive -and $_.gpu_mem_avail -and $null -ne $_.gpu_com_mb } | ForEach-Object { [double]$_.gpu_com_mb })
    $g3d = @($samples | Where-Object { $_.alive -and $_.gpu_eng_avail -and $null -ne $_.gpu3d_pct } | ForEach-Object { [double]$_.gpu3d_pct })

    $timePos = $null; $presentedFps = $null; $dropped = $null; $late = $null; $voDrop = $null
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

    $statusLog = ''
    if (Test-Path -LiteralPath $StdoutLog) { $statusLog += Get-Content -LiteralPath $StdoutLog -Raw -ErrorAction SilentlyContinue }
    if (Test-Path -LiteralPath $StderrLog) { $statusLog += "`n" + (Get-Content -LiteralPath $StderrLog -Raw -ErrorAction SilentlyContinue) }
    if ($Player -eq 'mpv' -and $statusLog) {
      $statusLines = @([regex]::Matches($statusLog, 'STATUS[^\r\n]*') | ForEach-Object { $_.Value })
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

    $status = if ($samples.Count -eq 0) {
      'no-samples'
    } elseif ($null -ne $exitCode -and $exitCode -ne 0 -and -not $killedByHarness) {
      "failed(exit=$exitCode)"
    } elseif ($Player -eq 'mpv' -and -not $playbackStarted) {
      'incomplete(no-playback-anchor)'
    } elseif ($exitedEarly) {
      'incomplete(early-exit)'
    } else {
      'ok'
    }
    if ($null -ne $exitCode) { $note += "; exit_code=$exitCode" }

    $gpuMemAvail = $gDed.Count -gt 0
    $gpuEngAvail = $g3d.Count -gt 0
    $cpuAvg = if ($validCpu.Count) { [double]($validCpu | Measure-Object -Average).Average } else { $null }
    $cpuMax = if ($validCpu.Count) { [double]($validCpu | Measure-Object -Maximum).Maximum } else { $null }
    $wsAvg = if ($wsVals.Count) { [double]($wsVals | Measure-Object -Average).Average } else { $null }
    $wsMax = if ($wsVals.Count) { [double]($wsVals | Measure-Object -Maximum).Maximum } else { $null }
    $privAvg = if ($privVals.Count) { [double]($privVals | Measure-Object -Average).Average } else { $null }
    $privMax = if ($privVals.Count) { [double]($privVals | Measure-Object -Maximum).Maximum } else { $null }
    $gDedAvg = if ($gpuMemAvail) { [double]($gDed | Measure-Object -Average).Average } else { $null }
    $gDedMax = if ($gpuMemAvail) { [double]($gDed | Measure-Object -Maximum).Maximum } else { $null }
    $gComAvg = if ($gpuMemAvail -and $gCom.Count) { [double]($gCom | Measure-Object -Average).Average } else { $null }
    $gComMax = if ($gpuMemAvail -and $gCom.Count) { [double]($gCom | Measure-Object -Maximum).Maximum } else { $null }
    $g3dAvg = if ($gpuEngAvail) { [double]($g3d | Measure-Object -Average).Average } else { $null }
    $g3dMax = if ($gpuEngAvail) { [double]($g3d | Measure-Object -Maximum).Maximum } else { $null }
    if (-not $gpuMemAvail -and -not $gpuEngAvail) {
      $note += '; GPU perf counters unavailable or no matching PID samples'
    } else {
      $note += "; per-process GPU perf counters refreshed ~2s (mem=$gpuMemAvail, engine=$gpuEngAvail); nvidia-smi overall util/mem sampled each tick in raw samples"
    }
    $note += "; alive_samples=$($aliveSamples.Count)/$($samples.Count)"
    foreach ($samp in $samples) {
      $obj = [ordered]@{ player = $Player; run_index = $RunIndex }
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
    if ($gpuJob) { try { Stop-Job $gpuJob -ErrorAction SilentlyContinue } catch {}; try { Remove-Job $gpuJob -Force -ErrorAction SilentlyContinue } catch {} }
    if ($MpvPipeName) { Disconnect-MpvIpc }
    Stop-ProcessTree -RootPid $rootPid
  }
}

# --- main ---
if ($DurationSeconds -lt 1) { throw "DurationSeconds must be >= 1 (got $DurationSeconds)" }
if ($SampleIntervalMs -lt 50) { throw "SampleIntervalMs must be >= 50 (got $SampleIntervalMs)" }
if ($Runs -lt 1) { throw "Runs must be >= 1 (got $Runs)" }

$benchMutex = New-Object System.Threading.Mutex($false, 'Local\NovaGpuCompareBenchMutex')
$hasLock = $false
try {
  try {
    $hasLock = $benchMutex.WaitOne(0)
  } catch [System.Threading.AbandonedMutexException] {
    $hasLock = $true
  }
  if (-not $hasLock) {
    throw 'Another gpu_compare.ps1 benchmark is currently running on this host. Concurrent GPU/display runs are blocked to avoid contaminating measurements.'
  }

  $rows = New-Object System.Collections.Generic.List[object]
  $notes = New-Object System.Collections.Generic.List[string]
  $script:RawSamples = New-Object System.Collections.Generic.List[object]

  if (-not ($SkipNova -and $SkipMpv)) {
    $File = Assert-SafeLocalMediaPath -Candidate $File

    $mpv = $null
    if (-not $SkipMpv) { $mpv = Find-Mpv }
    $nova = Find-Nova
    if ($nova.ContainsKey('Note') -and $nova.Note) { $notes.Add([string]$nova.Note) }

    $screenInfo = Get-TargetScreen
    if ($screenInfo.Warning) { $notes.Add($screenInfo.Warning) }
    $screen = $screenInfo.Screen
    $screenDesc = '{0} primary={1} bounds={2},{3},{4},{5}' -f $screen.DeviceName,$screen.Primary,$screen.Bounds.X,$screen.Bounds.Y,$screen.Bounds.Width,$screen.Bounds.Height
    $notes.Add("target screen: $screenDesc")
    Write-Host "Target screen: $screenDesc"

    if (-not $SkipNova) {
      $novaCrate = Join-Path $RepoRoot 'crates\nova-gpu-player'
      if ($nova.Missing -and (Test-Path -LiteralPath $novaCrate)) {
        $notes.Add('crates/nova-gpu-player exists')
        if ($BuildNova) {
          Write-Host 'Building nova-gpu-player: cargo build --release -p nova-gpu-player --bin gpu_player'
          & cargo build --release -p nova-gpu-player --bin gpu_player
          if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE" }
          $nova = Find-Nova
        } else {
          $notes.Add('crates/nova-gpu-player exists but -BuildNova not set')
        }
      }
    }

    $mpvArgs = @(
      '--no-config',
      '--hwdec=d3d11va',
      '--video-sync=display-resample',
      '--interpolation',
      '--no-osc',
      '--quiet',
      '--idle=yes',
      '--force-window=yes',
      '--keep-open=yes',
      '--pause=no',
      '--osd-level=0',
      '--term-status-msg=STATUS t=${time-pos} fps=${estimated-vf-fps} drop=${frame-drop-count} mistimed=${mistimed-frame-count} vodrop=${vo-drop-frame-count}',
      "--geometry=${WindowWidth}x${WindowHeight}"
    )

    for ($run = 1; $run -le $Runs; $run++) {
      $order = if ($run % 2 -eq 1) { @('mpv','nova') } else { @('nova','mpv') }
      Write-Host "=== run $run/$Runs order: $($order -join ' -> ') ==="
      foreach ($which in $order) {
        if ($which -eq 'mpv' -and -not $SkipMpv) {
          $pipeName = "nova-bench-mpv-$timestamp-r$run"
          $margs = $mpvArgs + @("--input-ipc-server=\\.\pipe\$pipeName")
          $stdout = Join-Path $OutDir "gpu-compare-$timestamp-mpv-r$run.stdout.log"
          $stderr = Join-Path $OutDir "gpu-compare-$timestamp-mpv-r$run.stderr.log"
          Write-Host "Running mpv (run $run): $mpv"
          try {
            $row = Invoke-BenchRun -Player 'mpv' -Exe $mpv -ArgList $margs -MpvPipeName $pipeName -MpvFile $File -StdoutLog $stdout -StderrLog $stderr -MetricsSource 'Get-Process/Win32_Process + nvidia-smi per-tick + GPU perf counters snapshot + mpv IPC (time-pos,estimated-vf-fps,frame-drop-count,mistimed-frame-count,vo-drop-frame-count)' -Screen $screen -RunIndex $run
          } catch {
            $errMsg = $_.Exception.Message
            Write-Warning "mpv run $run threw error: $errMsg"
            $row = New-ResultRow -Player 'mpv' -Binary $mpv -Status 'error' -Note "exception: $errMsg" -WallSeconds $null -Samples 0 `
              -CpuAvgPct $null -CpuMaxPct $null -WsAvgMb $null -WsMaxMb $null -PrivAvgMb $null -PrivMaxMb $null `
              -GpuDedicatedAvgMb $null -GpuDedicatedMaxMb $null -GpuCommittedAvgMb $null -GpuCommittedMaxMb $null `
              -Gpu3DAvgPct $null -Gpu3DMaxPct $null -PresentedFps $null -DroppedFrames $null -LateFrames $null -MetricsSource 'error'
          }
          $row | Add-Member -NotePropertyName run_index -NotePropertyValue $run -Force
          $rows.Add($row) | Out-Null
          Write-Host "mpv done: status=$($row.status) wall=$($row.wall_duration_s)s samples=$($row.samples) fps=$($row.presented_fps)"
        }
        if ($which -eq 'nova' -and -not $SkipNova) {
          if ($nova.Missing) {
            if ($run -eq 1) {
              $missingNote = [string]$nova.Note
              $row = New-ResultRow -Player 'gpu_player' -Binary (Join-Path $RepoRoot 'target\release\gpu_player.exe') -Status 'missing-binary' -Note $missingNote -WallSeconds $null -Samples 0 `
                -CpuAvgPct $null -CpuMaxPct $null -WsAvgMb $null -WsMaxMb $null -PrivAvgMb $null -PrivMaxMb $null `
                -GpuDedicatedAvgMb $null -GpuDedicatedMaxMb $null -GpuCommittedAvgMb $null -GpuCommittedMaxMb $null `
                -Gpu3DAvgPct $null -Gpu3DMaxPct $null -PresentedFps $null -DroppedFrames $null -LateFrames $null -MetricsSource 'N/A'
              $row | Add-Member -NotePropertyName run_index -NotePropertyValue $run -Force
              $rows.Add($row) | Out-Null
            }
            continue
          }
          if ($nova.Kind -eq 'render_probe') {
            $nargs = @('--seconds', "$DurationSeconds", '--present-mode', 'fifo')
            $nm = 'Get-Process/Win32_Process + GPU Performance Counters; render_probe stdout summary'
          } else {
            # Resolved full path avoids any leading-dash option ambiguity.
            $nargs = @($File, '--seconds', "$DurationSeconds", '--width', "$WindowWidth", '--height', "$WindowHeight", '--x', "$($screen.Bounds.X)", '--y', "$($screen.Bounds.Y)")
            $nm = 'Get-Process/Win32_Process + nvidia-smi per-tick + GPU perf counters snapshot + gpu_player stdout'
          }
          $stdout = Join-Path $OutDir "gpu-compare-$timestamp-$($nova.Kind)-r$run.stdout.log"
          $stderr = Join-Path $OutDir "gpu-compare-$timestamp-$($nova.Kind)-r$run.stderr.log"
          Write-Host "Running $($nova.Kind) (run $run): $($nova.Path)"
          Write-Host "  args: $($nargs -join ' ')"
          try {
            $row = Invoke-BenchRun -Player $nova.Kind -Exe $nova.Path -ArgList $nargs -MpvPipeName $null -StdoutLog $stdout -StderrLog $stderr -MetricsSource $nm -Screen $screen -RunIndex $run
            if ($nova.Kind -eq 'render_probe' -and (Test-Path -LiteralPath $stdout)) {
              $out = Get-Content -LiteralPath $stdout -Raw -ErrorAction SilentlyContinue
              if ($out -match 'achieved:\s*([0-9.]+)\s*fps') { $row.presented_fps = [math]::Round([double]$Matches[1],3) }
              if ($out -match 'late \(>[^\)]*\):\s*(\d+)') { $row.late_frames = [double]$Matches[1] }
              if ($out -match 'dropped \(missed refresh slots\):\s*(\d+)') { $row.dropped_frames = [double]$Matches[1] }
              $row.note += '; parsed render_probe summary'
            } elseif (Test-Path -LiteralPath $stdout) {
              $out = Get-Content -LiteralPath $stdout -Raw -ErrorAction SilentlyContinue
              if ($out -match 'presented:\s*(\d+)\s*frames,\s*([0-9.]+)\s*fps') {
                $row.presented_fps = [math]::Round([double]$Matches[2], 3)
                $row.note += "; gpu_player presented_frames=$($Matches[1]) achieved=$($Matches[2]) fps"
              }
              if ($out -match 'frames:\s*uploaded\s*\d+,\s*worker sent\s*\d+,\s*dropped\s*(\d+),\s*late\s*(\d+)') {
                $row.dropped_frames = [double]$Matches[1]
                $row.late_frames = [double]$Matches[2]
                $row.note += "; gpu_player dropped=$($Matches[1]) late=$($Matches[2])"
              } elseif ($out -match 'late:\s*(\d+)[^\r\n]*dropped refresh slots:\s*(\d+)') {
                $row.late_frames = [double]$Matches[1]
                $row.dropped_frames = [double]$Matches[2]
                $row.note += "; gpu_player late=$($Matches[1]) dropped=$($Matches[2])"
              }
              if ($out -match 'upload p50/p99:\s*([0-9.]+)\s*/\s*([0-9.]+)\s*ms') { $row.note += "; upload p50/p99=$($Matches[1])/$($Matches[2]) ms" }
              $row.note += '; parsed gpu_player stdout summary'
            }
          } catch {
            $errMsg = $_.Exception.Message
            Write-Warning "$($nova.Kind) run $run threw error: $errMsg"
            $row = New-ResultRow -Player $nova.Kind -Binary $nova.Path -Status 'error' -Note "exception: $errMsg" -WallSeconds $null -Samples 0 `
              -CpuAvgPct $null -CpuMaxPct $null -WsAvgMb $null -WsMaxMb $null -PrivAvgMb $null -PrivMaxMb $null `
              -GpuDedicatedAvgMb $null -GpuDedicatedMaxMb $null -GpuCommittedAvgMb $null -GpuCommittedMaxMb $null `
              -Gpu3DAvgPct $null -Gpu3DMaxPct $null -PresentedFps $null -DroppedFrames $null -LateFrames $null -MetricsSource 'error'
          }
          $row | Add-Member -NotePropertyName run_index -NotePropertyValue $run -Force
          $rows.Add($row) | Out-Null
          Write-Host "$($nova.Kind) done: status=$($row.status) wall=$($row.wall_duration_s)s samples=$($row.samples) cpu_avg=$($row.cpu_avg_pct)%"
        }
      }
    }
  } else {
    $notes.Add('Both -SkipNova and -SkipMpv were set; emitted empty schema-valid artifacts.')
  }

  # stable schema order
  $columns = @(
    'timestamp','player','binary','file','display_target','duration_target_s','wall_duration_s','samples',
    'cpu_avg_pct','cpu_max_pct','working_set_avg_mb','working_set_max_mb','private_avg_mb','private_max_mb',
    'gpu_dedicated_avg_mb','gpu_dedicated_max_mb','gpu_committed_avg_mb','gpu_committed_max_mb',
    'gpu_engine_3d_avg_pct','gpu_engine_3d_max_pct','presented_fps','dropped_frames','late_frames',
    'metrics_source','status','note','run_index'
  )

  $rawPath = Join-Path $OutDir "gpu-compare-$timestamp-raw-samples.csv"
  if ($script:RawSamples -and $script:RawSamples.Count -gt 0) {
    $script:RawSamples | Export-Csv -Path $rawPath -NoTypeInformation -Encoding UTF8
    $notes.Add("raw samples: $rawPath")
  }

  $colCount = $columns.Count
  $uniqueCols = @($columns | Select-Object -Unique)
  if ($uniqueCols.Count -ne $colCount) { throw "CSV schema has duplicate columns: $($columns -join ',')" }
  foreach ($r in $rows) {
    $vals = @($columns | ForEach-Object { $r.$_ })
    if ($vals.Count -ne $colCount) { throw "CSV row field count mismatch for player=$($r.player): got $($vals.Count) expected $colCount" }
  }
  if ($rows.Count -gt 0) {
    $rows | Select-Object $columns | Export-Csv -Path $csvPath -NoTypeInformation -Encoding UTF8
  } else {
    (($columns | ForEach-Object { '"' + $_ + '"' }) -join ',') | Set-Content -Path $csvPath -Encoding UTF8
  }
  $writtenHeader = (Get-Content -Path $csvPath -TotalCount 1)
  $writtenCols = @($writtenHeader -split ',')
  if ($writtenCols.Count -ne $colCount) { throw "Written CSV header count mismatch: got $($writtenCols.Count) expected $colCount" }

  function Get-Percentile {
    param([object[]]$Values, [double]$Pct)
    $v = @($Values | Where-Object { $null -ne $_ -and (-not ($_ -is [string] -and $_ -eq '')) } | ForEach-Object { [double]$_ } | Sort-Object)
    if ($v.Count -eq 0) { return $null }
    $idx = [int][math]::Max(0, [math]::Min($v.Count - 1, [math]::Ceiling($Pct / 100.0 * $v.Count) - 1))
    return [math]::Round([double]$v[$idx], 3)
  }

  $summaryCols = @('cpu_avg_pct','cpu_max_pct','working_set_avg_mb','working_set_max_mb','private_avg_mb','private_max_mb','gpu_dedicated_avg_mb','gpu_dedicated_max_mb','gpu_committed_avg_mb','gpu_committed_max_mb','gpu_engine_3d_avg_pct','gpu_engine_3d_max_pct','presented_fps','dropped_frames','late_frames')
  $summaryRows = @()
  foreach ($pl in @($rows | Select-Object -ExpandProperty player -Unique)) {
    $pr = @($rows | Where-Object { $_.player -eq $pl })
    $obj = [ordered]@{ player = $pl; runs = $pr.Count }
    foreach ($c in $summaryCols) {
      $vals = @($pr | ForEach-Object { $_.$c })
      $obj[$c + '_p50'] = Get-Percentile -Values $vals -Pct 50
      $obj[$c + '_p95'] = Get-Percentile -Values $vals -Pct 95
    }
    $summaryRows += [pscustomobject]$obj
  }
  $summaryPath = Join-Path $OutDir "gpu-compare-$timestamp-summary.csv"
  if ($summaryRows.Count -gt 0) {
    $summaryRows | Export-Csv -Path $summaryPath -NoTypeInformation -Encoding UTF8
  } else {
    $sumHeaders = @('player','runs') + @($summaryCols | ForEach-Object { $_ + '_p50'; $_ + '_p95' })
    (($sumHeaders | ForEach-Object { '"' + $_ + '"' }) -join ',') | Set-Content -Path $summaryPath -Encoding UTF8
  }
  Write-Host "Summary CSV: $summaryPath"

  $md = @()
  $md += '# GPU Compare Benchmark'
  $md += ''
  $md += "- Generated: $(Get-Date -Format 'yyyy-MM-dd HH:mm:ss K')"
  $md += "- File: ``$File``"
  $md += "- Duration target: ${DurationSeconds}s"
  $md += "- Display target: $DisplayTarget"
  $md += "- Sample interval: ${SampleIntervalMs}ms"
  $md += "- CSV: ``$csvPath``"
  $md += ''
  $md += '## Notes'
  $md += ''
  foreach ($n in $notes) { $md += "- $n" }
  $md += '- CPU% is cumulative process-tree CPU seconds delta / wall delta / logical CPU count * 100 (preserving exited child CPU).'
  $md += '- GPU metrics come from Windows GPU Performance Counters (Dedicated Usage, Total Committed, 3D engine utilization) filtered across the process tree; memory and engine counter availability are tracked independently.'
  $md += '- mpv args include: --hwdec=d3d11va --video-sync=display-resample --interpolation --no-osc --quiet (plus --no-config, --idle=yes, IPC loadfile, window geometry).'
  $md += '- No display mode/refresh/resolution/HDR changes are made by this script.'
  $md += ''
  $md += '## Results'
  $md += ''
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
  $md += ''
  $md += '## Percentile summary (p50 / p95 across runs)'
  $md += ''
  $sumCols = @('cpu_avg_pct','working_set_avg_mb','private_avg_mb','gpu_dedicated_avg_mb','gpu_engine_3d_avg_pct','presented_fps','dropped_frames','late_frames')
  $md += '| player | runs | ' + (($sumCols | ForEach-Object { "$_ p50 / p95" }) -join ' | ') + ' |'
  $md += '| --- | --- | ' + (($sumCols | ForEach-Object { '---' }) -join ' | ') + ' |'
  foreach ($sr in $summaryRows) {
    $vals = @($sumCols | ForEach-Object {
      $a = $sr.($_ + '_p50'); $b = $sr.($_ + '_p95')
      if ($null -eq $a -or ($a -is [string] -and $a -eq '')) { 'N/A' } else { "$a / $(if($null -eq $b -or ($b -is [string] -and $b -eq '')){'N/A'}else{$b})" }
    })
    $md += '| ' + $sr.player + ' | ' + $sr.runs + ' | ' + ($vals -join ' | ') + ' |'
  }
  $md += ''
  $md += "Summary CSV: ``$summaryPath``"
  $md += ''
  $md += '## Raw logs'
  $md += ''
  Get-ChildItem $OutDir -Filter "gpu-compare-$timestamp*" | ForEach-Object { $md += "- ``$($_.FullName)``" }
  $md | Set-Content -Path $mdPath -Encoding UTF8

  Write-Host ''
  Write-Host "CSV: $csvPath"
  Write-Host "MD:  $mdPath"
  if ($rows.Count -gt 0) {
    $rows | Select-Object $columns | Format-Table -AutoSize
  }
} finally {
  if ($hasLock) {
    try { $benchMutex.ReleaseMutex() } catch {}
  }
  $benchMutex.Dispose()
}

# Removes stale Cargo target directories from agent worktrees and old scratch
# files. A target is skipped while any cargo lock is held, and while its
# .rustc_info.json is newer than -Hours.
param(
    [int]$Hours = 3,
    [switch]$DryRun
)

$ErrorActionPreference = 'Continue'
$worktreeBase = 'C:\Users\ash\.local\share\opencode\worktree\5b61db'
$mainTarget = 'C:\Users\ash\Vibes\nova-player\target'
$logPath = Join-Path $env:LOCALAPPDATA 'nova-player\cleanup.log'
$cutoff = (Get-Date).AddHours(-$Hours)

function Write-Log([string]$Message) {
    $dir = Split-Path $logPath
    if (-not (Test-Path $dir)) { New-Item -ItemType Directory -Path $dir -Force | Out-Null }
    if ((Test-Path $logPath) -and ((Get-Item $logPath).Length -gt 256KB)) {
        Move-Item $logPath "$logPath.old" -Force
    }
    "$(Get-Date -Format s) $Message" | Add-Content -Path $logPath
}

function Test-CargoBusy([string]$target) {
    foreach ($profile in @('debug', 'release')) {
        $lock = Join-Path $target "$profile\.cargo-lock"
        if (Test-Path $lock) {
            try {
                $stream = [System.IO.File]::Open($lock, 'Open', 'ReadWrite', 'None')
                $stream.Dispose()
            } catch {
                return $true
            }
        }
    }
    return $false
}

function Get-LastBuild([string]$target) {
    $newest = (Get-Item $target).LastWriteTime
    $info = Join-Path $target '.rustc_info.json'
    if (Test-Path $info) {
        $t = (Get-Item $info).LastWriteTime
        if ($t -gt $newest) { $newest = $t }
    }
    foreach ($profile in @('debug', 'release')) {
        $lock = Join-Path $target "$profile\.cargo-lock"
        if (Test-Path $lock) {
            $t = (Get-Item $lock).LastWriteTime
            if ($t -gt $newest) { $newest = $t }
        }
    }
    return $newest
}

$targets = @()
if (Test-Path $worktreeBase) {
    Get-ChildItem $worktreeBase -Directory | ForEach-Object {
        $target = Join-Path $_.FullName 'target'
        if (Test-Path $target) { $targets += $target }
    }
}
if (Test-Path $mainTarget) { $targets += $mainTarget }

$freeBefore = (Get-PSDrive C).Free
$removed = 0
$skipped = 0
foreach ($target in $targets) {
    $last = Get-LastBuild $target
    if ($last -ge $cutoff) { $skipped++; continue }
    if (Test-CargoBusy $target) { $skipped++; continue }
    $label = $target -replace [regex]::Escape($worktreeBase + '\'), ''
    if ($DryRun) {
        Write-Output "WOULD REMOVE $label (last build $last)"
        continue
    }
    try {
        Remove-Item -LiteralPath $target -Recurse -Force -ErrorAction Stop
        $removed++
        Write-Log "removed $label"
    } catch {
        Write-Log "failed $label : $($_.Exception.Message)"
    }
}

$tempRoot = Join-Path $env:LOCALAPPDATA 'Temp'
$tempCutoff = (Get-Date).AddHours(-24)
if (Test-Path (Join-Path $tempRoot 'opencode')) {
    Get-ChildItem (Join-Path $tempRoot 'opencode') -Recurse -File -ErrorAction SilentlyContinue |
        Where-Object { $_.LastWriteTime -lt $tempCutoff } |
        ForEach-Object {
            if (-not $DryRun) {
                try { Remove-Item -LiteralPath $_.FullName -Force -ErrorAction Stop } catch { }
            }
        }
}
Get-ChildItem $tempRoot -Directory -Filter 'nova-*' -ErrorAction SilentlyContinue |
    Where-Object { $_.LastWriteTime -lt (Get-Date).AddDays(-7) } |
    ForEach-Object {
        if (-not $DryRun) {
            try { Remove-Item -LiteralPath $_.FullName -Recurse -Force -ErrorAction Stop } catch { }
        }
    }

$freeAfter = (Get-PSDrive C).Free
$reclaimed = [math]::Round(($freeAfter - $freeBefore) / 1GB, 1)
Write-Output "cleanup: removed=$removed skipped=$skipped reclaimed=${reclaimed}GiB free=$([math]::Round($freeAfter / 1GB, 1))GiB"
Write-Log "removed=$removed skipped=$skipped reclaimed=${reclaimed}GiB"

<#
.SYNOPSIS
  Reproducible release packaging for Nova Player (Windows x64).

.DESCRIPTION
  Checks toolchain, builds release, optionally runs tests and copies one
  portable EXE to dist\NovaPlayer-Portable-<version>.exe.

  No admin rights. No installer. No signing. No network access.
  Code signing, an installer/MSIX and publishing are out of scope.
  The portable EXE expects FFmpeg and optional playback tools on PATH.

.EXAMPLE
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build.ps1
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build.ps1 -SkipTests
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build.ps1 -SkipBuild   # staging-only dry run; not a release
#>
[CmdletBinding()]
param(
    [switch]$SkipTests,
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'

function Test-RequiredTool {
    param([string]$Name, [switch]$Optional)
    $cmd = Get-Command $Name -ErrorAction SilentlyContinue
    if ($null -eq $cmd) {
        if ($Optional) {
            Write-Warning "$Name not found on PATH (optional; the native backend will be used)."
        } else {
            throw "Required tool '$Name' was not found on PATH."
        }
    } else {
        Write-Host "  $Name : $($cmd.Source)"
    }
}

function Invoke-Cargo {
    param([string[]]$Arguments, [string]$Label)
    Write-Host "==> $Label"
    & cargo @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$Label failed (exit code $LASTEXITCODE)."
    }
}

try {
    $root = Split-Path -Parent $PSScriptRoot
    $dist = Join-Path $root 'dist'

    Write-Host '==> Checking tools'
    Test-RequiredTool -Name 'cargo'
    Test-RequiredTool -Name 'rustc'
    Test-RequiredTool -Name 'ffmpeg'
    Test-RequiredTool -Name 'ffprobe'

    $manifest = Get-Content -LiteralPath (Join-Path $root 'Cargo.toml') -Raw
    if ($manifest -notmatch '(?m)^version\s*=\s*"([^"]+)"') {
        throw 'Could not read package version from Cargo.toml.'
    }
    $version = $Matches[1]
    $portable = Join-Path $dist "NovaPlayer-Portable-$version.exe"
    Write-Host "==> Version $version"

    if ($SkipBuild) {
        Write-Warning '-SkipBuild: using the existing EXE; this is not a reproducible release build.'
    } else {
        Push-Location $root
        try {
            Invoke-Cargo -Arguments @('build', '--release') -Label 'cargo build --release'
            if (-not $SkipTests) {
                Invoke-Cargo -Arguments @('test') -Label 'cargo test'
            } else {
                Write-Host '==> cargo test skipped (-SkipTests)'
            }
        } finally {
            Pop-Location
        }
    }

    $exe = Join-Path $root 'target\release\nova-player.exe'
    if (-not (Test-Path -LiteralPath $exe)) {
        throw "Release executable not found: $exe"
    }

    # Only remove the artifact this script owns; leave unrelated files in dist\ alone.
    if (Test-Path -LiteralPath $portable) { Remove-Item -LiteralPath $portable -Force }
    New-Item -ItemType Directory -Path $dist -Force | Out-Null

    Write-Host "==> Copying $portable"
    Copy-Item -LiteralPath $exe -Destination $portable
    $hash = (Get-FileHash -LiteralPath $portable -Algorithm SHA256).Hash
    Write-Host ''
    Write-Host "Portable : $portable"
    Write-Host "SHA256   : $hash"

    foreach ($gpuName in @('nova-player-gpu.exe', 'nova-gpu-player.exe')) {
        $gpuExe = Join-Path $root "target\release\$gpuName"
        if (Test-Path -LiteralPath $gpuExe -PathType Leaf) {
            $gpuOut = Join-Path $dist ("NovaPlayer-Gpu-$version.exe")
            Copy-Item -LiteralPath $gpuExe -Destination $gpuOut -Force
            $gpuHash = (Get-FileHash -LiteralPath $gpuOut -Algorithm SHA256).Hash
            Write-Host "GPU      : $gpuOut"
            Write-Host "SHA256   : $gpuHash"
        }
    }
    Write-Host ''
} catch {
    Write-Host "Packaging failed: $($_.Exception.Message)" -ForegroundColor Red
    exit 1
}

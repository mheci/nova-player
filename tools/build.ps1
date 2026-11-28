<#
.SYNOPSIS
  Reproducible release packaging for Nova Player (Windows x64).

.DESCRIPTION
  Checks toolchain, builds release, optionally runs tests, stages
  dist\NovaPlayer-<version>\, zips it and prints SHA256 hashes.

  No admin rights. No installer. No signing. No network access.
  Code signing, an installer/MSIX and publishing are out of scope.
  The app icon is not embedded in the binary yet; see docs/BRAND.md
  for the one-line ViewportBuilder::with_icon integration.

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
    Test-RequiredTool -Name 'mpv' -Optional

    $manifest = Get-Content -LiteralPath (Join-Path $root 'Cargo.toml') -Raw
    if ($manifest -notmatch '(?m)^version\s*=\s*"([^"]+)"') {
        throw 'Could not read package version from Cargo.toml.'
    }
    $version = $Matches[1]
    $name = "NovaPlayer-$version"
    $stage = Join-Path $dist $name
    $zip = Join-Path $dist "$name.zip"
    Write-Host "==> Version $version"

    if ($SkipBuild) {
        Write-Warning '-SkipBuild: staging the existing EXE only; this is not a reproducible release build.'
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

    # Only remove artifacts this script owns; leave unrelated files in dist\ alone.
    if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
    if (Test-Path -LiteralPath $zip) { Remove-Item -LiteralPath $zip -Force }
    New-Item -ItemType Directory -Path $stage -Force | Out-Null

    Write-Host "==> Staging $stage"
    Copy-Item -LiteralPath $exe -Destination (Join-Path $stage 'nova-player.exe')
    Copy-Item -LiteralPath (Join-Path $root 'README.md') -Destination (Join-Path $stage 'README.md')

    $licensePath = Join-Path $root 'LICENSE'
    if (-not (Test-Path -LiteralPath $licensePath)) {
        throw "LICENSE file is missing at $licensePath"
    }
    Copy-Item -LiteralPath $licensePath -Destination (Join-Path $stage 'LICENSE.txt')
    Copy-Item -LiteralPath (Join-Path $root 'NOTICE') -Destination (Join-Path $stage 'NOTICE')
    Add-Content -LiteralPath (Join-Path $stage 'LICENSE.txt') -Value "`r`nThird-party components and external tools keep their own licenses; see THIRD-PARTY.md.`r`nThis archive is unsigned and has no installer." -Encoding UTF8

    if (Test-Path -LiteralPath (Join-Path $root 'docs\THIRD-PARTY.md')) {
        Copy-Item -LiteralPath (Join-Path $root 'docs\THIRD-PARTY.md') -Destination (Join-Path $stage 'THIRD-PARTY.md')
    }
    foreach ($dir in @('assets', 'docs')) {
        $src = Join-Path $root $dir
        $dest = Join-Path $stage $dir
        if (Test-Path -LiteralPath $src) {
            # Destination must exist first, or Copy-Item creates a *file* named assets/docs.
            New-Item -ItemType Directory -Path $dest -Force | Out-Null
            Copy-Item -Path (Join-Path $src '*') -Destination $dest -Recurse -Force
        }
    }

    Write-Host "==> Zipping $zip"
    Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip -CompressionLevel Optimal -Force

    $zipHash = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash
    $exeHash = (Get-FileHash -LiteralPath (Join-Path $stage 'nova-player.exe') -Algorithm SHA256).Hash
    Write-Host ''
    Write-Host "Archive : $zip"
    Write-Host "SHA256  : $zipHash"
    Write-Host "EXE     : $exeHash"
    Write-Host ''
} catch {
    Write-Host "Packaging failed: $($_.Exception.Message)" -ForegroundColor Red
    exit 1
}

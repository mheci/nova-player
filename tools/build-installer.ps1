<#
.SYNOPSIS
  Builds the unsigned Nova Player Inno Setup installer without administrator rights.

.DESCRIPTION
  Finds ISCC, reads the package version from Cargo.toml unless -Version is set,
  fetches or reuses verified vendor tools, optionally runs tools\build.ps1,
  stages the release files, compiles dist\NovaPlayer-Setup-<version>.exe and
  prints its SHA256 hash. Nothing is installed. FFmpeg and yt-dlp are bundled
  only in the Setup executable.

.EXAMPLE
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build-installer.ps1

.EXAMPLE
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build-installer.ps1 -SkipTests

.EXAMPLE
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build-installer.ps1 -SkipBuild -Version 0.1.0

.EXAMPLE
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build-installer.ps1 -RefreshVendor

.EXAMPLE
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build-installer.ps1 -VendorDir D:\nova-vendor-cache
#>
[CmdletBinding()]
param(
    [string]$Version,
    [switch]$SkipBuild,
    [switch]$SkipTests,
    [string]$VendorDir,
    [switch]$RefreshVendor
)

$ErrorActionPreference = 'Stop'

function Write-Step {
    param([string]$Message)
    Write-Host "==> $Message"
}

function Find-Iscc {
    $command = Get-Command 'ISCC' -CommandType Application -ErrorAction SilentlyContinue
    if ($null -ne $command) {
        return $command.Source
    }

    $bases = @($env:ProgramFiles, ${env:ProgramFiles(x86)}, (Join-Path $env:LOCALAPPDATA 'Programs')) |
        Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    foreach ($base in $bases) {
        $candidate = Join-Path $base 'Inno Setup 6\ISCC.exe'
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            return $candidate
        }
    }
    return $null
}

try {
    $root = Split-Path -Parent $PSScriptRoot
    $dist = Join-Path $root 'dist'
    $manifestPath = Join-Path $root 'Cargo.toml'
    $manifest = Get-Content -LiteralPath $manifestPath -Raw
    if ($manifest -notmatch '(?m)^version\s*=\s*"([^"]+)"') {
        throw 'Could not read package version from Cargo.toml.'
    }
    $packageVersion = $Matches[1]
    if ([string]::IsNullOrWhiteSpace($Version)) {
        $Version = $packageVersion
    }
    if ($Version -notmatch '^(\d+\.\d+\.\d+(?:\.\d+)?)(?:-[0-9A-Za-z.-]+)?$') {
        throw "Unsupported installer version '$Version'. Use a version such as 0.1.0, 0.1.0.1 or 0.1.0-rc.1."
    }
    # Inno Setup version fields need a numeric value; the prerelease suffix stays
    # in artifact names, release tags and notes.
    $appVersion = $Matches[1]

    Write-Step "Version $Version (installer version $appVersion)"
    Write-Step 'Locating Inno Setup 6 compiler'
    $iscc = Find-Iscc
    if ($null -eq $iscc) {
        throw "ISCC.exe was not found on PATH or in a standard Inno Setup 6 location. Install it manually, then rerun this script: winget install JRSoftware.InnoSetup"
    }
    Write-Host "  ISCC: $iscc"

    if ([string]::IsNullOrWhiteSpace($VendorDir)) {
        $VendorDir = Join-Path $root 'vendor'
    }
    $VendorDir = [System.IO.Path]::GetFullPath($VendorDir)

    Push-Location $root
    try {
        Write-Step 'Preparing verified bundled tools'
        $fetchScript = Join-Path $root 'tools\fetch-vendor-tools.ps1'
        $psExe = Join-Path $PSHOME 'powershell.exe'
        if ($PSVersionTable.PSEdition -eq 'Core') {
            $psExe = Join-Path $PSHOME 'pwsh.exe'
        }
        $fetchArgs = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $fetchScript, '-VendorDir', $VendorDir)
        if ($RefreshVendor) { $fetchArgs += '-RefreshVendor' }
        & $psExe @fetchArgs
        if ($LASTEXITCODE -ne 0) {
            throw "Vendor staging failed (exit code $LASTEXITCODE)."
        }
        $vendorManifest = Get-Content -LiteralPath (Join-Path $VendorDir 'tools-manifest.json') -Raw | ConvertFrom-Json
        $ffmpegTool = @($vendorManifest.tools | Where-Object { $_.tool -eq 'FFmpeg' })
        $ytdlpTool = @($vendorManifest.tools | Where-Object { $_.tool -eq 'yt-dlp' })
        $rqbitTool = @($vendorManifest.tools | Where-Object { $_.tool -eq 'rqbit' })
        if (($ffmpegTool.Count -ne 1) -or ($ytdlpTool.Count -ne 1) -or ($rqbitTool.Count -ne 1)) {
            throw 'Vendor manifest must contain exactly one FFmpeg, yt-dlp and rqbit entry.'
        }

        if ($SkipBuild) {
            Write-Warning '-SkipBuild: using the existing target\release\nova-player.exe; this is not a reproducible release build.'
        } else {
            Write-Step 'Building and staging the portable release'
            $buildScript = Join-Path $root 'tools\build.ps1'
            $buildArgs = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $buildScript)
            if ($SkipTests) {
                $buildArgs += '-SkipTests'
            }
            & $psExe @buildArgs
            if ($LASTEXITCODE -ne 0) {
                throw "Release build failed (exit code $LASTEXITCODE)."
            }
        }

        $sourceExe = Join-Path $root 'target\release\nova-player.exe'
        if (-not (Test-Path -LiteralPath $sourceExe -PathType Leaf)) {
            throw "Release executable not found: $sourceExe"
        }

        $stage = Join-Path $dist "NovaPlayer-Setup-$Version"
        if (Test-Path -LiteralPath $stage) {
            Remove-Item -LiteralPath $stage -Recurse -Force
        }
        New-Item -ItemType Directory -Path $stage -Force | Out-Null

        Write-Step "Staging $stage"
        Copy-Item -LiteralPath $sourceExe -Destination (Join-Path $stage 'nova-player.exe')
        Copy-Item -LiteralPath (Join-Path $root 'README.md') -Destination (Join-Path $stage 'README.md')
        Copy-Item -LiteralPath (Join-Path $root 'LICENSE') -Destination (Join-Path $stage 'LICENSE.txt')
        Copy-Item -LiteralPath (Join-Path $root 'LICENSING.md') -Destination (Join-Path $stage 'LICENSING.md')
        Copy-Item -LiteralPath (Join-Path $root 'NOTICE') -Destination (Join-Path $stage 'NOTICE')
        Copy-Item -LiteralPath (Join-Path $root 'THIRD-PARTY.md') -Destination (Join-Path $stage 'THIRD-PARTY.md')
        $docsDir = Join-Path $stage 'docs'
        New-Item -ItemType Directory -Path $docsDir -Force | Out-Null
        Copy-Item -LiteralPath (Join-Path $root 'docs\rust-engine-license-report.md') -Destination (Join-Path $docsDir 'rust-engine-license-report.md')
        $destination = Join-Path $stage 'assets'
        New-Item -ItemType Directory -Path $destination -Force | Out-Null
        Copy-Item -Path (Join-Path $root 'assets\*') -Destination $destination -Recurse -Force
        foreach ($dir in @('tools', 'licenses')) {
            $source = Join-Path $VendorDir $dir
            if (-not (Test-Path -LiteralPath $source -PathType Container)) {
                throw "Verified vendor directory is missing: $source"
            }
            Copy-Item -LiteralPath $source -Destination $stage -Recurse -Force
        }

        $sourceHash = (Get-FileHash -LiteralPath $sourceExe -Algorithm SHA256).Hash
        $stagedExe = Join-Path $stage 'nova-player.exe'
        $stagedHash = (Get-FileHash -LiteralPath $stagedExe -Algorithm SHA256).Hash
        if ($stagedHash -ne $sourceHash) {
            throw 'The staged executable does not match target\release\nova-player.exe.'
        }

        Write-Step 'Compiling the installer'
        $oldSourceDir = [Environment]::GetEnvironmentVariable('NOVA_SOURCE_DIR', 'Process')
        $oldStageDir = [Environment]::GetEnvironmentVariable('NOVA_STAGE_DIR', 'Process')
        try {
            [Environment]::SetEnvironmentVariable('NOVA_SOURCE_DIR', $root, 'Process')
            [Environment]::SetEnvironmentVariable('NOVA_STAGE_DIR', $stage, 'Process')
            $compilerArgs = @(
                "/DAppVersion=$appVersion",
                "/DAppVersionFull=$Version",
                "/DFFmpegVersion=$($ffmpegTool[0].version)",
                "/DYtdlpVersion=$($ytdlpTool[0].version)",
                "/DRqbitVersion=$($rqbitTool[0].version)",
                (Join-Path $root 'installer\nova.iss')
            )
            & $iscc @compilerArgs
            if ($LASTEXITCODE -ne 0) {
                throw "Installer compilation failed (exit code $LASTEXITCODE)."
            }
        } finally {
            [Environment]::SetEnvironmentVariable('NOVA_SOURCE_DIR', $oldSourceDir, 'Process')
            [Environment]::SetEnvironmentVariable('NOVA_STAGE_DIR', $oldStageDir, 'Process')
        }

        $setup = Join-Path $dist "NovaPlayer-Setup-$Version.exe"
        if (-not (Test-Path -LiteralPath $setup -PathType Leaf)) {
            throw "ISCC completed without creating the expected installer: $setup"
        }
        $setupHash = (Get-FileHash -LiteralPath $setup -Algorithm SHA256).Hash
        Write-Host ''
        Write-Host "Stage   : $stage"
        Write-Host "Setup   : $setup"
        Write-Host "SHA256  : $setupHash"
        Write-Host ''
    } finally {
        Pop-Location
    }
} catch {
    Write-Host "Installer build failed: $($_.Exception.Message)" -ForegroundColor Red
    exit 1
}

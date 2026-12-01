<#
.SYNOPSIS
  Downloads, verifies and stages the third-party tools bundled by the Nova Setup.

.DESCRIPTION
  Uses official Gyan, shinchiro/mpv-winbuild-cmake, yt-dlp, rqbit and 7-Zip
  release metadata. Downloads are cached under vendor\. A valid tools-manifest.json and
  its files are reused without network access. -RefreshVendor resolves upstream
  again and downloads only changed archives. No bundled runtime binary is executed.

.EXAMPLE
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools\fetch-vendor-tools.ps1

.EXAMPLE
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools\fetch-vendor-tools.ps1 -RefreshVendor

.EXAMPLE
  pwsh -NoProfile -ExecutionPolicy Bypass -File tools\fetch-vendor-tools.ps1 -VendorDir D:\nova-vendor-cache
#>
[CmdletBinding()]
param(
    [string]$VendorDir,
    [switch]$RefreshVendor
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$root = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($VendorDir)) {
    $VendorDir = Join-Path $root 'vendor'
}
$VendorDir = [System.IO.Path]::GetFullPath($VendorDir)
$cache = Join-Path $VendorDir 'cache'
$manifestPath = Join-Path $VendorDir 'tools-manifest.json'

function Write-Step {
    param([string]$Message)
    Write-Host "==> $Message"
}

function ConvertFrom-WebContent {
    param($Content)
    if ($Content -is [byte[]]) {
        return [System.Text.Encoding]::UTF8.GetString($Content)
    }
    return [string]$Content
}

# GitHub's asset CDN occasionally serves an expired signed redirect (HTTP 618)
# or a transient 5xx. Retry with backoff before failing the release build.
function Invoke-WithRetry {
    param([scriptblock]$Action, [string]$Label)
    $delay = 2
    for ($attempt = 1; $attempt -le 5; $attempt++) {
        try {
            return & $Action
        } catch {
            if ($attempt -eq 5) { throw }
            Write-Warning "$Label failed (attempt $attempt/5): $($_.Exception.Message)"
            Start-Sleep -Seconds $delay
            $delay *= 2
        }
    }
}

# Only the GitHub API endpoints used below receive the build token. An exact
# host match prevents a lookalike host from receiving it.
$vendorTokenHosts = @('api.github.com')

function Get-GitHubHeaders {
    param([string]$Url)
    $headers = @{ 'User-Agent' = 'nova-player-build' }
    if (-not $env:GITHUB_TOKEN) { return $headers }
    try {
        $uri = [Uri]$Url
    } catch {
        return $headers
    }
    if ($uri.Scheme -eq 'https' -and $vendorTokenHosts -contains $uri.Host) {
        $headers['Authorization'] = "Bearer $env:GITHUB_TOKEN"
    }
    return $headers
}

function Get-ApiJson {
    param([string]$Url)
    $response = Invoke-WithRetry -Label "GitHub API $Url" -Action {
        Invoke-WebRequest -UseBasicParsing -Uri $Url -Headers (Get-GitHubHeaders $Url) -TimeoutSec 120
    }
    return (ConvertFrom-WebContent $response.Content) | ConvertFrom-Json
}

function Get-TextUrl {
    param([string]$Url)
    $response = Invoke-WithRetry -Label "fetch $Url" -Action {
        Invoke-WebRequest -UseBasicParsing -Uri $Url -Headers (Get-GitHubHeaders $Url) -TimeoutSec 120
    }
    return ConvertFrom-WebContent $response.Content
}

function Assert-FileHash {
    param([string]$Path, [string]$Expected, [string]$Label)
    if ($Expected -notmatch '^[0-9a-fA-F]{64}$') {
        throw "$Label did not provide a valid SHA256."
    }
    $actual = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash
    if ($actual -ine $Expected) {
        throw "$Label SHA256 mismatch. Expected $Expected, found $actual."
    }
}

function Get-CacheFile {
    param([string]$Url, [string]$Path, [string]$ExpectedHash, [long]$ExpectedSize = 0)
    if (Test-Path -LiteralPath $Path -PathType Leaf) {
        try {
            Assert-FileHash -Path $Path -Expected $ExpectedHash -Label (Split-Path -Leaf $Path)
            if (($ExpectedSize -gt 0) -and ((Get-Item -LiteralPath $Path).Length -ne $ExpectedSize)) {
                throw 'Cached file size does not match upstream metadata.'
            }
            return $Path
        } catch {
            Write-Warning "Replacing an invalid cached file: $Path. $($_.Exception.Message)"
        }
    }

    New-Item -ItemType Directory -Path (Split-Path -Parent $Path) -Force | Out-Null
    $part = "$Path.part"
    if (Test-Path -LiteralPath $part) { Remove-Item -LiteralPath $part -Force }
    try {
        Invoke-WithRetry -Label "download $(Split-Path -Leaf $Path)" -Action {
            if (Test-Path -LiteralPath $part) { Remove-Item -LiteralPath $part -Force }
            Invoke-WebRequest -UseBasicParsing -Uri $Url -OutFile $part -Headers @{ 'User-Agent' = 'nova-player-build' } -TimeoutSec 600
            Assert-FileHash -Path $part -Expected $ExpectedHash -Label (Split-Path -Leaf $Path)
            if (($ExpectedSize -gt 0) -and ((Get-Item -LiteralPath $part).Length -ne $ExpectedSize)) {
                throw 'Downloaded file size does not match upstream metadata.'
            }
        } | Out-Null
        Move-Item -LiteralPath $part -Destination $Path -Force
    } finally {
        if (Test-Path -LiteralPath $part) { Remove-Item -LiteralPath $part -Force }
    }
    return $Path
}

function Get-RequiredAsset {
    param($Release, [string]$Pattern)
    $assets = @($Release.assets | Where-Object { $_.name -match $Pattern })
    if ($assets.Count -ne 1) {
        throw "Expected exactly one release asset matching '$Pattern', found $($assets.Count)."
    }
    $asset = $assets[0]
    if ([string]$asset.digest -notmatch '^sha256:([0-9a-fA-F]{64})$') {
        throw "Release asset '$($asset.name)' has no usable SHA256 digest."
    }
    $hash = $Matches[1]
    return [pscustomobject]@{
        Name = $asset.name
        Url = $asset.browser_download_url
        Hash = $hash
        Size = [long]$asset.size
    }
}

function Assert-RelativePath {
    param([string]$Path)
    $normalized = $Path.Replace('/', '\')
    if ([System.IO.Path]::IsPathRooted($normalized) -or $normalized.StartsWith('\\') -or $normalized.Contains(':')) {
        throw "Unsafe absolute path in vendor metadata: $Path"
    }
    if ($normalized -split '\\' -contains '..') {
        throw "Unsafe parent path in vendor metadata: $Path"
    }
}

function Test-VendorCache {
    param([string]$Directory)
    $candidate = Join-Path $Directory 'tools-manifest.json'
    if (-not (Test-Path -LiteralPath $candidate -PathType Leaf)) { return $false }
    try {
        $manifest = Get-Content -LiteralPath $candidate -Raw | ConvertFrom-Json
        if ($manifest.schemaVersion -ne 1) { return $false }
        $tools = @($manifest.tools)
        if ($tools.Count -ne 4) { return $false }
        foreach ($requiredTool in @('FFmpeg', 'mpv', 'yt-dlp', 'rqbit')) {
            if (@($tools | Where-Object { $_.tool -eq $requiredTool }).Count -ne 1) { return $false }
        }
        foreach ($tool in $tools) {
            if ([string]::IsNullOrWhiteSpace([string]$tool.version) -or
                [string]::IsNullOrWhiteSpace([string]$tool.archive.sha256) -or
                [string]::IsNullOrWhiteSpace([string]$tool.sourceUrl)) {
                return $false
            }
            if (@($tool.files).Count -eq 0) { return $false }
            foreach ($file in @($tool.files)) {
                Assert-RelativePath -Path ([string]$file.path)
                $path = Join-Path $Directory ([string]$file.path)
                if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { return $false }
                Assert-FileHash -Path $path -Expected ([string]$file.sha256) -Label ([string]$file.path)
            }
        }
        if (-not (Test-Path -LiteralPath (Join-Path $Directory 'licenses\SOURCE-OFFER.txt') -PathType Leaf)) {
            return $false
        }
        return $true
    } catch {
        Write-Warning "Vendor cache at $Directory is incomplete or invalid. $($_.Exception.Message)"
        return $false
    }
}

function Get-SevenZr {
    $release = Get-ApiJson 'https://api.github.com/repos/ip7z/7zip/releases/latest'
    $asset = Get-RequiredAsset -Release $release -Pattern '^7zr\.exe$'
    $path = Join-Path $cache "7zr-$($release.tag_name).exe"
    Get-CacheFile -Url $asset.Url -Path $path -ExpectedHash $asset.Hash -ExpectedSize $asset.Size | Out-Null
    return [pscustomobject]@{
        Path = $path
        Version = $release.tag_name
        Url = $asset.Url
        Hash = $asset.Hash
        Size = $asset.Size
    }
}

function Expand-SevenZip {
    param([string]$Archive, [string]$Destination, [string]$SevenZr)
    New-Item -ItemType Directory -Path $Destination -Force | Out-Null
    $listing = (& $SevenZr l -slt -ba $Archive | Out-String)
    if ($LASTEXITCODE -ne 0) { throw "7zr could not list $Archive (exit code $LASTEXITCODE)." }
    foreach ($line in ($listing -split '\r?\n')) {
        if ($line -match '^Path = (.+)$') {
            Assert-RelativePath -Path $Matches[1]
        }
    }
    & $SevenZr x -y -bd "-o$Destination" $Archive | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "7zr could not extract $Archive (exit code $LASTEXITCODE)." }

    $root = [System.IO.Path]::GetFullPath($Destination).TrimEnd('\') + '\'
    $items = @(Get-ChildItem -LiteralPath $Destination -Recurse -Force)
    foreach ($item in $items) {
        $full = [System.IO.Path]::GetFullPath($item.FullName)
        if (-not $full.StartsWith($root, [System.StringComparison]::OrdinalIgnoreCase)) {
            throw "Extracted path escaped the staging directory: $full"
        }
        if (($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Archive contains an unsupported reparse point: $full"
        }
    }
}

function Assert-X64Executable {
    param([string]$Path)
    $stream = [System.IO.File]::OpenRead($Path)
    $reader = [System.IO.BinaryReader]::new($stream)
    try {
        if ($stream.Length -lt 64) { throw "Not a valid PE file: $Path" }
        $stream.Position = 0x3C
        $peOffset = $reader.ReadInt32()
        if (($peOffset -lt 0) -or ($peOffset -gt ($stream.Length - 6))) { throw "Not a valid PE file: $Path" }
        $stream.Position = $peOffset
        if ($reader.ReadUInt32() -ne 0x00004550) { throw "Not a valid PE file: $Path" }
        $machine = $reader.ReadUInt16()
        if ($machine -ne 0x8664) { throw "Expected an x64 PE file, found machine 0x{0:X4}: $Path" -f $machine }
    } finally {
        $reader.Dispose()
    }
}

function Copy-License {
    param([string]$Source, [string]$DestinationDirectory, [string]$Prefix, [string]$ExtractRoot = '')
    if ([string]::IsNullOrEmpty($ExtractRoot)) {
        $name = "$Prefix-$(Split-Path -Leaf $Source)"
    } else {
        $relative = $Source.Substring($ExtractRoot.Length).TrimStart('\')
        $safe = $relative.Replace('\', '-').Replace('/', '-')
        $name = "$Prefix-$safe"
    }
    $destination = Join-Path $DestinationDirectory $name
    Copy-Item -LiteralPath $Source -Destination $destination -Force
    return $destination
}

function New-ToolManifest {
    param(
        [string]$Tool,
        [string]$Version,
        [string]$ArchiveUrl,
        [string]$ArchiveHash,
        [long]$ArchiveSize,
        [string]$License,
        [string]$SourceUrl,
        [string[]]$RuntimeFiles,
        [string[]]$LicenseFiles,
        [string]$WorkRoot
    )
    $files = @()
    foreach ($path in @($RuntimeFiles + $LicenseFiles)) {
        $relative = $path.Substring($WorkRoot.Length).TrimStart('\').Replace('\', '/')
        $item = Get-Item -LiteralPath $path
        $files += [pscustomobject]@{
            path = $relative
            bytes = [long]$item.Length
            sha256 = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash
        }
    }
    $licenses = @($LicenseFiles | ForEach-Object {
        $_.Substring($WorkRoot.Length).TrimStart('\').Replace('\', '/')
    })
    return [pscustomobject]@{
        tool = $Tool
        version = $Version
        architecture = 'x64'
        license = $License
        sourceUrl = $SourceUrl
        archive = [pscustomobject]@{
            url = $ArchiveUrl
            bytes = $ArchiveSize
            sha256 = $ArchiveHash
        }
        licenseFiles = $licenses
        files = $files
    }
}

if (-not $RefreshVendor -and (Test-VendorCache -Directory $VendorDir)) {
    $cached = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
    Write-Step 'Using verified vendor cache (no network required)'
    foreach ($tool in $cached.tools) {
        Write-Host "  $($tool.tool) $($tool.version): $($tool.archive.sha256)"
    }
    return
}

Write-Step "Preparing vendor cache $VendorDir"
New-Item -ItemType Directory -Path $cache -Force | Out-Null
$work = Join-Path $VendorDir ('.staging-' + [guid]::NewGuid().ToString('N'))
$tools = Join-Path $work 'tools'
$licenses = Join-Path $work 'licenses'
New-Item -ItemType Directory -Path $tools -Force | Out-Null
New-Item -ItemType Directory -Path $licenses -Force | Out-Null

try {
    Write-Step 'Resolving and verifying the build-time 7zr extractor'
    $sevenZr = Get-SevenZr

    Write-Step 'Fetching Gyan FFmpeg release-full'
    $ffmpegUrl = 'https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-full.7z'
    $ffmpegVersion = (Get-TextUrl "$ffmpegUrl.ver").Trim()
    if ($ffmpegVersion -notmatch '^\d+(?:\.\d+){1,3}$') { throw "Gyan returned an invalid FFmpeg version: $ffmpegVersion" }
    $checksumText = Get-TextUrl "$ffmpegUrl.sha256"
    if ($checksumText -notmatch '([0-9a-fA-F]{64})') { throw 'Gyan did not publish a usable FFmpeg archive SHA256.' }
    $ffmpegHash = $Matches[1]
    $ffmpegRelease = Get-ApiJson 'https://api.github.com/repos/GyanD/codexffmpeg/releases/latest'
    if ($ffmpegRelease.tag_name -ne $ffmpegVersion) { throw "Gyan version metadata disagrees: archive $ffmpegVersion, release $($ffmpegRelease.tag_name)." }
    $ffmpegSource = "https://github.com/FFmpeg/FFmpeg/tree/n$ffmpegVersion"
    if ($ffmpegRelease.body -match 'Source:\s*(https://github\.com/FFmpeg/FFmpeg/commit/[0-9a-f]+)') {
        $ffmpegSource = $Matches[1]
    }
    $ffmpegArchive = Join-Path $cache 'ffmpeg-release-full.7z'
    Get-CacheFile -Url $ffmpegUrl -Path $ffmpegArchive -ExpectedHash $ffmpegHash | Out-Null
    $ffmpegExtract = Join-Path $work 'extract\ffmpeg'
    Expand-SevenZip -Archive $ffmpegArchive -Destination $ffmpegExtract -SevenZr $sevenZr.Path
    $ffmpegExe = @(Get-ChildItem -LiteralPath $ffmpegExtract -Recurse -File -Filter 'ffmpeg.exe')
    $ffprobeExe = @(Get-ChildItem -LiteralPath $ffmpegExtract -Recurse -File -Filter 'ffprobe.exe')
    if (($ffmpegExe.Count -ne 1) -or ($ffprobeExe.Count -ne 1) -or ($ffmpegExe[0].DirectoryName -ne $ffprobeExe[0].DirectoryName)) {
        throw 'The Gyan archive does not contain one matching ffmpeg.exe/ffprobe.exe pair.'
    }
    $ffmpegRuntime = @()
    foreach ($source in @($ffmpegExe[0], $ffprobeExe[0])) {
        $destination = Join-Path $tools $source.Name
        Copy-Item -LiteralPath $source.FullName -Destination $destination
        Assert-X64Executable -Path $destination
        $ffmpegRuntime += $destination
    }
    $ffmpegLicenseFiles = @()
    $licenseCandidates = @(Get-ChildItem -LiteralPath $ffmpegExtract -Recurse -File | Where-Object { $_.Name -match '^(COPYING|LICENSE|Copyright|README)' })
    if ($licenseCandidates.Count -eq 0) { throw 'The Gyan archive contains no COPYING or license documents.' }
    foreach ($source in $licenseCandidates) {
        $ffmpegLicenseFiles += Copy-License -Source $source.FullName -DestinationDirectory $licenses -Prefix 'FFmpeg' -ExtractRoot $ffmpegExtract
    }
    $ffmpegTool = New-ToolManifest -Tool 'FFmpeg' -Version $ffmpegVersion -ArchiveUrl $ffmpegUrl -ArchiveHash $ffmpegHash -ArchiveSize (Get-Item -LiteralPath $ffmpegArchive).Length -License 'GPL-3.0-or-later' -SourceUrl $ffmpegSource -RuntimeFiles $ffmpegRuntime -LicenseFiles $ffmpegLicenseFiles -WorkRoot $work

    Write-Step 'Fetching shinchiro mpv x86_64'
    $mpvRelease = Get-ApiJson 'https://api.github.com/repos/shinchiro/mpv-winbuild-cmake/releases/latest'
    $mpvAsset = Get-RequiredAsset -Release $mpvRelease -Pattern '^mpv-x86_64-\d{8}-git-[0-9a-f]+\.7z$'
    if ($mpvAsset.Name -notmatch '^mpv-x86_64-(\d{8})-git-([0-9a-f]+)\.7z$') { throw "Unexpected mpv asset name: $($mpvAsset.Name)" }
    $mpvVersion = "$($Matches[1])-$($Matches[2])"
    $mpvRevision = $Matches[2]
    $mpvArchive = Join-Path $cache $mpvAsset.Name
    Get-CacheFile -Url $mpvAsset.Url -Path $mpvArchive -ExpectedHash $mpvAsset.Hash -ExpectedSize $mpvAsset.Size | Out-Null
    $mpvExtract = Join-Path $work 'extract\mpv'
    Expand-SevenZip -Archive $mpvArchive -Destination $mpvExtract -SevenZr $sevenZr.Path
    $mpvExe = @(Get-ChildItem -LiteralPath $mpvExtract -Recurse -File -Filter 'mpv.exe')
    if ($mpvExe.Count -ne 1) { throw "Expected one mpv.exe in the release archive, found $($mpvExe.Count)." }
    $mpvDir = $mpvExe[0].DirectoryName
    $mpvRuntime = @()
    $mpvRootFiles = @(Get-ChildItem -LiteralPath $mpvDir -File | Where-Object { $_.Extension -in @('.exe', '.dll', '.com') })
    foreach ($source in $mpvRootFiles) {
        $destination = Join-Path $tools $source.Name
        Copy-Item -LiteralPath $source.FullName -Destination $destination
        if ($source.Extension -in @('.exe', '.dll')) { Assert-X64Executable -Path $destination }
        $mpvRuntime += $destination
    }
    foreach ($directoryName in @('shaders', 'fonts')) {
        $sourceDir = Join-Path $mpvDir $directoryName
        if (Test-Path -LiteralPath $sourceDir -PathType Container) {
            $destinationDir = Join-Path $tools $directoryName
            Copy-Item -LiteralPath $sourceDir -Destination $destinationDir -Recurse -Force
            $mpvRuntime += @(Get-ChildItem -LiteralPath $destinationDir -Recurse -File | ForEach-Object { $_.FullName })
        }
    }
    if (@($mpvRuntime | Where-Object { [System.IO.Path]::GetExtension($_) -eq '.dll' }).Count -eq 0) {
        throw 'The mpv archive contains no runtime DLLs.'
    }
    $mpvLicenseFiles = @()
    foreach ($name in @('Copyright', 'LICENSE.GPL', 'LICENSE.LGPL')) {
        $url = "https://raw.githubusercontent.com/mpv-player/mpv/$mpvRevision/$name"
        $text = Get-TextUrl $url
        $destination = Join-Path $licenses "mpv-$name.txt"
        [System.IO.File]::WriteAllText($destination, $text, [System.Text.UTF8Encoding]::new($false))
        $mpvLicenseFiles += $destination
    }
    $mpvTool = New-ToolManifest -Tool 'mpv' -Version $mpvVersion -ArchiveUrl $mpvAsset.Url -ArchiveHash $mpvAsset.Hash -ArchiveSize $mpvAsset.Size -License 'GPL-2.0-or-later; bundled dependencies retain their own licenses' -SourceUrl "https://github.com/mpv-player/mpv/tree/$mpvRevision" -RuntimeFiles $mpvRuntime -LicenseFiles $mpvLicenseFiles -WorkRoot $work

    Write-Step 'Fetching yt-dlp and verifying SHA2-256SUMS'
    $ytdlpRelease = Get-ApiJson 'https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest'
    $ytdlpAsset = Get-RequiredAsset -Release $ytdlpRelease -Pattern '^yt-dlp\.exe$'
    $sumsAsset = Get-RequiredAsset -Release $ytdlpRelease -Pattern '^SHA2-256SUMS$'
    $sumsPath = Join-Path $cache "yt-dlp-$($ytdlpRelease.tag_name)-SHA2-256SUMS"
    Get-CacheFile -Url $sumsAsset.Url -Path $sumsPath -ExpectedHash $sumsAsset.Hash -ExpectedSize $sumsAsset.Size | Out-Null
    $sums = Get-Content -LiteralPath $sumsPath -Raw
    $sumMatch = [regex]::Match($sums, '(?m)^([0-9a-fA-F]{64})\s+\*?yt-dlp\.exe\s*$')
    if (-not $sumMatch.Success) { throw 'SHA2-256SUMS has no yt-dlp.exe entry.' }
    $ytdlpHash = $sumMatch.Groups[1].Value
    if ($ytdlpHash -ine $ytdlpAsset.Hash) { throw 'yt-dlp.exe digest disagrees with SHA2-256SUMS.' }
    $ytdlpArchive = Join-Path $cache "yt-dlp-$($ytdlpRelease.tag_name).exe"
    Get-CacheFile -Url $ytdlpAsset.Url -Path $ytdlpArchive -ExpectedHash $ytdlpHash -ExpectedSize $ytdlpAsset.Size | Out-Null
    $ytdlpRuntime = Join-Path $tools 'yt-dlp.exe'
    Copy-Item -LiteralPath $ytdlpArchive -Destination $ytdlpRuntime
    Assert-X64Executable -Path $ytdlpRuntime
    $ytdlpLicenseFiles = @()
    foreach ($entry in @(@('LICENSE', 'yt-dlp-LICENSE.txt'), @('THIRD_PARTY_LICENSES.txt', 'yt-dlp-THIRD-PARTY-LICENSES.txt'))) {
        $url = "https://raw.githubusercontent.com/yt-dlp/yt-dlp/$($ytdlpRelease.tag_name)/$($entry[0])"
        $text = Get-TextUrl $url
        $destination = Join-Path $licenses $entry[1]
        [System.IO.File]::WriteAllText($destination, $text, [System.Text.UTF8Encoding]::new($false))
        $ytdlpLicenseFiles += $destination
    }
    $ytdlpTool = New-ToolManifest -Tool 'yt-dlp' -Version $ytdlpRelease.tag_name -ArchiveUrl $ytdlpAsset.Url -ArchiveHash $ytdlpHash -ArchiveSize $ytdlpAsset.Size -License 'Unlicense; PyInstaller-bundled components retain their own licenses' -SourceUrl "https://github.com/yt-dlp/yt-dlp/tree/$($ytdlpRelease.tag_name)" -RuntimeFiles @($ytdlpRuntime) -LicenseFiles $ytdlpLicenseFiles -WorkRoot $work

    Write-Step 'Fetching rqbit and verifying its release digest'
    $rqbitRelease = Get-ApiJson 'https://api.github.com/repos/ikatson/rqbit/releases/latest'
    $rqbitAsset = Get-RequiredAsset -Release $rqbitRelease -Pattern '^rqbit\.exe$'
    $rqbitArchive = Join-Path $cache "rqbit-$($rqbitRelease.tag_name).exe"
    Get-CacheFile -Url $rqbitAsset.Url -Path $rqbitArchive -ExpectedHash $rqbitAsset.Hash -ExpectedSize $rqbitAsset.Size | Out-Null
    $rqbitRuntime = Join-Path $tools 'rqbit.exe'
    Copy-Item -LiteralPath $rqbitArchive -Destination $rqbitRuntime
    Assert-X64Executable -Path $rqbitRuntime
    $rqbitLicenseText = Get-TextUrl "https://raw.githubusercontent.com/ikatson/rqbit/$($rqbitRelease.tag_name)/LICENSE"
    $rqbitLicense = Join-Path $licenses 'rqbit-LICENSE.txt'
    [System.IO.File]::WriteAllText($rqbitLicense, $rqbitLicenseText, [System.Text.UTF8Encoding]::new($false))
    $rqbitTool = New-ToolManifest -Tool 'rqbit' -Version $rqbitRelease.tag_name -ArchiveUrl $rqbitAsset.Url -ArchiveHash $rqbitAsset.Hash -ArchiveSize $rqbitAsset.Size -License 'Apache-2.0; bundled dependencies retain their own licenses' -SourceUrl "https://github.com/ikatson/rqbit/tree/$($rqbitRelease.tag_name)" -RuntimeFiles @($rqbitRuntime) -LicenseFiles @($rqbitLicense) -WorkRoot $work

    $manifest = [ordered]@{
        schemaVersion = 1
        generatedUtc = [DateTime]::UtcNow.ToString('o')
        tools = @($ffmpegTool, $mpvTool, $ytdlpTool, $rqbitTool)
        extractor = [pscustomobject]@{
            tool = '7zr'
            version = $sevenZr.Version
            url = $sevenZr.Url
            sha256 = $sevenZr.Hash
            bytes = $sevenZr.Size
            bundled = $false
        }
    }

    $offer = @(
        'Nova Player bundled third-party source offer',
        '',
        'Nova Player itself remains under the MIT license in LICENSE.',
        'The bundled tools are separate works and keep their own licenses.',
        'Exact versions, binary archive URLs and SHA256 hashes are in tools-manifest.json.',
        ''
    )
    foreach ($tool in $manifest.tools) {
        $offer += "$($tool.tool) $($tool.version)"
        $offer += "  License: $($tool.license)"
        $offer += "  Binary: $($tool.archive.url)"
        $offer += "  SHA256: $($tool.archive.sha256)"
        $offer += "  Source: $($tool.sourceUrl)"
        if ($tool.tool -eq 'FFmpeg') {
            $offer += "  Build scripts: https://github.com/GyanD/codexffmpeg/releases/tag/$($tool.version)"
        }
        if ($tool.tool -eq 'mpv') {
            $offer += "  Windows build: https://github.com/shinchiro/mpv-winbuild-cmake/releases/tag/$($mpvRelease.tag_name)"
        }
        $offer += ''
    }
    $offer += @(
        'Source code is available from the upstream URLs above at no charge.',
        'The distributor must verify that the exact source and all bundled dependency',
        'sources remain available before publishing a release. This file is not legal',
        'advice. GPL/LGPL distribution and source-offer obligations require counsel review.',
        'The build-only 7zr extractor is not included in the installed application.'
    )
    $offerPath = Join-Path $licenses 'SOURCE-OFFER.txt'
    [System.IO.File]::WriteAllText($offerPath, ($offer -join "`r`n") + "`r`n", [System.Text.UTF8Encoding]::new($false))

    $manifestJson = $manifest | ConvertTo-Json -Depth 8
    $newManifestPath = Join-Path $work 'tools-manifest.json'
    [System.IO.File]::WriteAllText($newManifestPath, $manifestJson, [System.Text.UTF8Encoding]::new($false))

    foreach ($name in @('tools', 'licenses')) {
        $destination = Join-Path $VendorDir $name
        if (Test-Path -LiteralPath $destination) { Remove-Item -LiteralPath $destination -Recurse -Force }
        Move-Item -LiteralPath (Join-Path $work $name) -Destination $destination
    }
    $destinationManifest = Join-Path $VendorDir 'tools-manifest.json'
    if (Test-Path -LiteralPath $destinationManifest) { Remove-Item -LiteralPath $destinationManifest -Force }
    Move-Item -LiteralPath $newManifestPath -Destination $destinationManifest

    Write-Step 'Vendor tools verified and staged'
    foreach ($tool in $manifest.tools) {
        $bytes = ($tool.files | Measure-Object -Property bytes -Sum).Sum
        Write-Host "  $($tool.tool) $($tool.version): $bytes installed bytes, archive SHA256 $($tool.archive.sha256)"
    }
    Write-Host "  Manifest: $destinationManifest"
} finally {
    if (Test-Path -LiteralPath $work) { Remove-Item -LiteralPath $work -Recurse -Force }
}

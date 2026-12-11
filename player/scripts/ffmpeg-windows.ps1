# FFmpeg for Windows builds: the Windows twin of build-ffmpeg.sh, with the same
# version, cache layout and completion stamp. Windows runners have no bash
# toolchain to build FFmpeg from source, so this pins a prebuilt of the same
# version instead (BtbN's LGPL shared build: DLLs + import libs + headers,
# d3d11va/dxva2 included).
#
# Usage (PowerShell 5.1 or later):
#   player\scripts\ffmpeg-windows.ps1              # make sure it is there
#   player\scripts\ffmpeg-windows.ps1 -PrintEnv    # + KEY=VALUE lines
#   player\scripts\ffmpeg-windows.ps1 -GithubEnv   # + into $GITHUB_ENV/$GITHUB_PATH
#
# Where: $env:FFMPEG_CACHE\ffmpeg-<version>-r<rev>\windows-x64, FFMPEG_CACHE
# defaulting to player\vendor. The archive is checked against its SHA-256;
# $env:FFMPEG_WINDOWS_URL overrides where it is downloaded from (a mirror).
param(
    [switch]$PrintEnv,
    [switch]$GithubEnv
)
$ErrorActionPreference = 'Stop'

# Same version as build-ffmpeg.sh. ConfigRev: bump when the archive below
# changes for the same version, so every cache takes the new one.
$FfmpegVersion = '8.1.4'
$ConfigRev = 1
$ArchiveUrl = 'https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-12-10-15-30/ffmpeg-n8.1.4-18-g22b33bc196-win64-lgpl-shared-8.1.zip'
$ArchiveSha256 = 'a7d6e31fcb430c7c1dfcfd476b587b33be5a5e32e68c00258995787849b44784'
if ($env:FFMPEG_WINDOWS_URL) { $ArchiveUrl = $env:FFMPEG_WINDOWS_URL }

$cacheRoot = if ($env:FFMPEG_CACHE) { $env:FFMPEG_CACHE } else { Join-Path $PSScriptRoot '..\vendor' }
$prefix = Join-Path $cacheRoot "ffmpeg-$FfmpegVersion-r$ConfigRev\windows-x64"
$stamp = Join-Path $prefix '.build-complete'

if (Test-Path $stamp) {
    Write-Host "FFmpeg $FfmpegVersion (r$ConfigRev) already at $prefix"
} else {
    # No stamp: nothing there yet, or an interrupted unpack. Start over.
    if (Test-Path $prefix) { Remove-Item -Recurse -Force $prefix }
    New-Item -ItemType Directory -Force $prefix | Out-Null
    $zip = Join-Path $prefix 'ffmpeg.zip'
    Write-Host "Downloading FFmpeg $FfmpegVersion from $ArchiveUrl"
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    $ProgressPreference = 'SilentlyContinue'
    Invoke-WebRequest -Uri $ArchiveUrl -OutFile $zip -UseBasicParsing
    $got = (Get-FileHash -Algorithm SHA256 $zip).Hash.ToLower()
    if ($got -ne $ArchiveSha256) {
        throw "FFmpeg archive has sha256 $got, expected $ArchiveSha256"
    }
    $unpack = Join-Path $prefix 'unpack'
    Expand-Archive -Path $zip -DestinationPath $unpack
    # The archive holds one top-level folder; its bin/include/lib become the prefix.
    $top = Get-ChildItem $unpack -Directory | Select-Object -First 1
    Get-ChildItem $top.FullName | Move-Item -Destination $prefix
    Remove-Item -Recurse -Force $unpack, $zip
    foreach ($need in 'bin\avcodec-*.dll', 'lib\avcodec.lib', 'include\libavcodec\avcodec.h') {
        if (-not (Test-Path (Join-Path $prefix $need))) { throw "FFmpeg archive lacks $need" }
    }
    Set-Content -Path $stamp -Value "$FfmpegVersion r$ConfigRev windows-x64"
    Write-Host "FFmpeg $FfmpegVersion unpacked to $prefix"
}

$prefix = (Resolve-Path $prefix).Path
$vars = [ordered]@{
    FFMPEG_DIR      = $prefix
    FFMPEG_LIB      = "$prefix\lib"
    PKG_CONFIG_PATH = "$prefix\lib\pkgconfig"
}
if ($PrintEnv) {
    foreach ($k in $vars.Keys) { Write-Output "$k=$($vars[$k])" }
    Write-Output "PATH+=$prefix\bin"
}
if ($GithubEnv) {
    foreach ($k in $vars.Keys) { Add-Content -Path $env:GITHUB_ENV -Value "$k=$($vars[$k])" }
    # The DLLs, for tests and tools that run the built binaries.
    Add-Content -Path $env:GITHUB_PATH -Value "$prefix\bin"
}

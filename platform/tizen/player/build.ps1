#!/usr/bin/env pwsh
# Build the Tizen MSE player into platform/tizen/player-dist/, the directory
# the Tizen shell loads (serve it as RP_BASE):
#
#   manifest.json                 the test app (player-test/), devReloadMs 2000
#   manifest-demo.json            the minimal demo instead (js/demo.js)
#   pkg/rustplayer_tizen*.{js,wasm}  wasm-bindgen, no-modules
#   polyfills.js, rustplayer-tizen.js   the JS API (global RustPlayerTizen)
#   test.js/.css/.html, demo.js/.css/.html
#   selftest/                     toolchain self-test (own manifest.json)
#   assets/                       ASS files from -AssDir + index.json
#
# Usage: ./build.ps1 [-Profile release|dev] [-AssDir <dir with .ass files>] [-OptLevel z|s|3]
#
# Samsung 2018/19 TVs run Chromium 56-63 on 32-bit ARM: MVP wasm only, no
# BigInt, ES2017, and every MB of wasm costs about a second of compile time.
#   * nightly + -Zbuild-std + target-cpu=mvp: std itself is rebuilt without
#     sign-ext / bulk-memory / non-trapping-fptoint / reference-types;
#   * size: LTO, one codegen unit, -OptLevel (default z: compile time on the
#     TV scales with code size; s is ~9 % more code), no debug info,
#     then wasm-opt -Oz restricted to MVP features (the wasm-opt wasm-pack
#     caches is enough: the input is MVP already) — set through
#     CARGO_PROFILE_* for this build only, the workspace profiles stay as
#     they are for the other platforms;
#   * scripts/check-wasm-mvp.mjs decodes every instruction and fails on any
#     post-MVP one; scripts/check-js-es2017.mjs rewrites the one post-ES2017
#     construct the wasm-bindgen glue emits (?. on a regex match) and fails
#     on any other.
# wasm-pack fetches the wasm-bindgen CLI matching Cargo.lock on first use.

param(
    [ValidateSet('release', 'dev')]
    [string]$Profile = 'release',
    [string]$AssDir = '',
    # Output of player-test/make-audio-asset.mjs (served as audio-asset/).
    [string]$AudioAssetDir = '',
    [ValidateSet('s', 'z', '3')]
    [string]$OptLevel = 'z',
    # Same pin as build.sh: rustc 1.102.0-nightly (781473635 2026-12-17).
    [string]$Nightly = 'nightly-2026-12-18'
)

# Native tools log to stderr; Windows PowerShell 5.1 would turn that into a
# terminating error under 'Stop'. Exit codes are checked explicitly instead.
$ErrorActionPreference = 'Continue'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$tizen = Split-Path -Parent $here
$dist = Join-Path $tizen 'player-dist'
Set-Location $here

if (-not (Get-Command wasm-pack -ErrorAction SilentlyContinue)) {
    throw "wasm-pack not found. Install with: cargo install wasm-pack"
}
rustup toolchain install $Nightly --profile minimal --component rust-src 2>&1 | Out-Null
rustup target add wasm32-unknown-unknown --toolchain $Nightly 2>&1 | Out-Null
if ($LASTEXITCODE -ne 0) { throw "rustup nightly / wasm32 target unavailable" }

$wasmOpt = Get-ChildItem "$env:LOCALAPPDATA\.wasm-pack\wasm-opt-*\bin\wasm-opt.exe" -ErrorAction SilentlyContinue | Select-Object -First 1
if ($wasmOpt) { $wasmOpt = $wasmOpt.FullName } else {
    $c = Get-Command wasm-opt -ErrorAction SilentlyContinue
    if ($c) { $wasmOpt = $c.Source }
}

function Build-Wasm([string]$crateDir, [string]$outDir, [string]$outName) {
    $env:RUSTUP_TOOLCHAIN = $Nightly
    # Setting RUSTFLAGS replaces .cargo/config.toml's target rustflags: repeat the cfg.
    $env:RUSTFLAGS = '--cfg=web_sys_unstable_apis -C target-cpu=mvp'
    if ($Profile -eq 'release') {
        $env:CARGO_PROFILE_RELEASE_OPT_LEVEL = $OptLevel
        $env:CARGO_PROFILE_RELEASE_LTO = 'true'
        $env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS = '1'
        $env:CARGO_PROFILE_RELEASE_DEBUG = 'false'
        $env:CARGO_PROFILE_RELEASE_PANIC = 'abort'
    }
    $wpArgs = @('build', $crateDir, '--target', 'no-modules', '--out-dir', $outDir, '--out-name', $outName, '--no-pack')
    if ($Profile -eq 'dev') { $wpArgs += '--dev' } else { $wpArgs += '--release' }
    $wpArgs += @('--', '-Zbuild-std=std,panic_abort')
    & wasm-pack @wpArgs 2>&1 | ForEach-Object { "$_" }
    $code = $LASTEXITCODE
    foreach ($v in 'RUSTFLAGS', 'RUSTUP_TOOLCHAIN', 'CARGO_PROFILE_RELEASE_OPT_LEVEL', 'CARGO_PROFILE_RELEASE_LTO',
        'CARGO_PROFILE_RELEASE_CODEGEN_UNITS', 'CARGO_PROFILE_RELEASE_DEBUG', 'CARGO_PROFILE_RELEASE_PANIC') {
        Remove-Item "Env:$v" -ErrorAction SilentlyContinue
    }
    if ($code -ne 0) { throw "wasm-pack failed for $crateDir ($code)" }

    $wasm = Join-Path $outDir "${outName}_bg.wasm"
    $before = (Get-Item $wasm).Length
    if ($Profile -eq 'release' -and $wasmOpt) {
        & $wasmOpt $wasm --mvp-features -Oz --strip-debug --strip-producers -o "$wasm.opt" 2>&1 | ForEach-Object { "$_" }
        if ($LASTEXITCODE -ne 0) { throw "wasm-opt failed" }
        Move-Item "$wasm.opt" $wasm -Force
    } elseif ($Profile -eq 'release') {
        Write-Warning "wasm-opt not found: module left unoptimized"
    }
    Write-Host ("{0}: {1:N2} MiB -> {2:N2} MiB" -f $outName, ($before / 1MB), ((Get-Item $wasm).Length / 1MB))

    node scripts/check-js-es2017.mjs (Join-Path $outDir "$outName.js") --fix
    if ($LASTEXITCODE -ne 0) { throw "$outName glue uses syntax Chromium 63 cannot parse" }
    node scripts/check-wasm-mvp.mjs $wasm
    if ($LASTEXITCODE -ne 0) { throw "$outName wasm is not MVP-only" }
}

Build-Wasm '.' "$dist/pkg" 'rustplayer_tizen'
# The ASS renderer, a second module loaded in a Worker on the first ASS track
# (built on its own: the main module above has the player's ass-render off).
Build-Wasm '../ass' "$dist/pkg-ass" 'rustplayer_tizen_ass'
Move-Item "$dist/pkg-ass/rustplayer_tizen_ass.js", "$dist/pkg-ass/rustplayer_tizen_ass_bg.wasm" "$dist/pkg/" -Force
Remove-Item "$dist/pkg-ass" -Recurse -Force
Build-Wasm '../selftest' "$dist/selftest/pkg" 'tizen_selftest'

# JS: player API, demo, test app, self-test harness.
Copy-Item js/* $dist -Force
Copy-Item ../player-test/* $dist -Force
Copy-Item ../selftest/js/* "$dist/selftest/" -Force
foreach ($f in 'polyfills.js', 'rustplayer-tizen.js', 'demo.js', 'test.js', 'selftest/selftest.js') {
    node scripts/check-js-es2017.mjs "$dist/$f"
    if ($LASTEXITCODE -ne 0) { throw "$f uses syntax Chromium 63 cannot parse" }
}

# ASS test assets (not in the repo: pass the directory that has them).
if ($AssDir) {
    New-Item -ItemType Directory -Force "$dist/assets" | Out-Null
    $list = @()
    foreach ($a in Get-ChildItem $AssDir -Filter *.ass) {
        Copy-Item $a.FullName "$dist/assets/" -Force
        $lang = if ($a.Name -match '\.(CZE|CES|CS)\.') { 'cs' } elseif ($a.Name -match '\.(ENG|EN)\.') { 'en' } else { 'und' }
        $list += @{ file = $a.Name; lang = $lang; label = $a.BaseName }
    }
    ConvertTo-Json -InputObject @($list) | ForEach-Object { [IO.File]::WriteAllText("$dist/assets/index.json", $_) }
    Write-Host "assets: $($list.Count) ASS file(s)"
}

if ($AudioAssetDir) {
    New-Item -ItemType Directory -Force "$dist/audio-asset" | Out-Null
    Copy-Item "$AudioAssetDir/*" "$dist/audio-asset/" -Force
    Write-Host "audio asset: $AudioAssetDir"
}

$version = Get-Date -Format 'yyyyMMdd-HHmmss'
function Write-Manifest([string]$path, [string[]]$styles, [string[]]$scripts) {
    @{
        version     = $version
        remoteLog   = $true
        devReloadMs = 2000
        styles      = @($styles)
        scripts     = @($scripts)
    } | ConvertTo-Json | ForEach-Object { [IO.File]::WriteAllText($path, $_) }
}
$common = @('version.js', 'polyfills.js', 'pkg/rustplayer_tizen.js', 'rustplayer-tizen.js')
[IO.File]::WriteAllText("$dist/version.js", "window.RP_BUNDLE_VERSION = '$version';`n")
[IO.File]::WriteAllText("$dist/selftest/version.js", "window.RP_BUNDLE_VERSION = '$version';`n")
Write-Manifest "$dist/manifest.json" @('test.css') ($common + 'test.js')
Write-Manifest "$dist/manifest-demo.json" @('demo.css') ($common + 'demo.js')
Write-Manifest "$dist/selftest/manifest.json" @() @('version.js', 'pkg/tizen_selftest.js', 'selftest.js')

$wasm = Get-Item "$dist/pkg/rustplayer_tizen_bg.wasm"
Write-Host ("built {0} ({1:N2} MiB player wasm), version {2}" -f $dist, ($wasm.Length / 1MB), $version)

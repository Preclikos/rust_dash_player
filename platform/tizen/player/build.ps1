#!/usr/bin/env pwsh
# Build the Tizen MSE player (bridge-tizen) into platform/tizen/player-dist/:
#
#   pkg/rustplayer_tizen.js + pkg/rustplayer_tizen_bg.wasm   wasm-bindgen, no-modules
#   polyfills.js, rustplayer-tizen.js                        the JS API (global RustPlayerTizen)
#   demo.js, demo.css, demo.html                             test harness (TV remote / keyboard)
#   manifest.json                                            what the Tizen shell loads
#
# Usage: ./build.ps1 [-Profile release|dev]
#
# Samsung 2018/19 TVs run Chromium 56-63: MVP wasm only, no BigInt, ES2017.
#   * nightly + -Zbuild-std + target-cpu=mvp: std itself is rebuilt without
#     sign-ext / bulk-memory / non-trapping-fptoint / reference-types (the
#     prebuilt std of current Rust has them all);
#   * scripts/check-wasm-mvp.mjs decodes every instruction and fails on any
#     post-MVP one;
#   * scripts/check-js-es2017.mjs rewrites the one post-ES2017 construct the
#     wasm-bindgen glue emits (?. on a regex match) and fails on any other.
# wasm-pack fetches the wasm-bindgen CLI matching Cargo.lock on first use.

param(
    [ValidateSet('release', 'dev')]
    [string]$Profile = 'release'
)

# Native tools log to stderr; Windows PowerShell 5.1 would turn that into a
# terminating error under 'Stop'. Exit codes are checked explicitly instead.
$ErrorActionPreference = 'Continue'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$dist = Join-Path (Split-Path -Parent $here) 'player-dist'
Set-Location $here

if (-not (Get-Command wasm-pack -ErrorAction SilentlyContinue)) {
    throw "wasm-pack not found. Install with: cargo install wasm-pack"
}
rustup toolchain install nightly --profile minimal --component rust-src 2>&1 | Out-Null
rustup target add wasm32-unknown-unknown --toolchain nightly 2>&1 | Out-Null
if ($LASTEXITCODE -ne 0) { throw "rustup nightly / wasm32 target unavailable" }

$env:RUSTUP_TOOLCHAIN = 'nightly'
# Setting RUSTFLAGS replaces .cargo/config.toml's target rustflags: repeat the cfg.
$env:RUSTFLAGS = '--cfg=web_sys_unstable_apis -C target-cpu=mvp'
$wpArgs = @('build', '.', '--target', 'no-modules', '--out-dir', "$dist/pkg", '--out-name', 'rustplayer_tizen', '--no-pack')
if ($Profile -eq 'dev') { $wpArgs += '--dev' } else { $wpArgs += '--release' }
$wpArgs += @('--', '-Zbuild-std=std,panic_abort')
& wasm-pack @wpArgs 2>&1 | ForEach-Object { "$_" }
if ($LASTEXITCODE -ne 0) { throw "wasm-pack failed ($LASTEXITCODE)" }
Remove-Item Env:RUSTFLAGS, Env:RUSTUP_TOOLCHAIN

node scripts/check-js-es2017.mjs "$dist/pkg/rustplayer_tizen.js" --fix
if ($LASTEXITCODE -ne 0) { throw "glue uses syntax Chromium 63 cannot parse" }
node scripts/check-wasm-mvp.mjs "$dist/pkg/rustplayer_tizen_bg.wasm"
if ($LASTEXITCODE -ne 0) { throw "wasm is not MVP-only" }

Copy-Item js/* $dist -Force
foreach ($f in 'polyfills.js', 'rustplayer-tizen.js', 'demo.js') {
    node scripts/check-js-es2017.mjs "$dist/$f"
    if ($LASTEXITCODE -ne 0) { throw "$f uses syntax Chromium 63 cannot parse" }
}

$version = Get-Date -Format 'yyyyMMdd-HHmmss'
@{
    version   = $version
    remoteLog = $true
    styles    = @('demo.css')
    scripts   = @('polyfills.js', 'pkg/rustplayer_tizen.js', 'rustplayer-tizen.js', 'demo.js')
} | ConvertTo-Json | ForEach-Object { [IO.File]::WriteAllText("$dist/manifest.json", $_) }

$wasm = Get-Item "$dist/pkg/rustplayer_tizen_bg.wasm"
Write-Host ("built {0} ({1:N1} MiB), manifest version {2}" -f $dist, ($wasm.Length / 1MB), $version)

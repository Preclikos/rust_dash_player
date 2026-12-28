#!/usr/bin/env bash
# Build the web TV (MSE) player bundle into platform/webtv/player-dist/ — the
# Linux / CI twin of build.ps1, producing the same layout:
#
#   manifest.json (test app), manifest-demo.json, version.js,
#   pkg/rustplayer_webtv{.js,_bg.wasm}, polyfills.js, rustplayer-webtv.js,
#   test.*, demo.*, selftest/, assets/ (with --ass-dir)
#
# Usage: platform/webtv/player/build.sh [--dev] [--opt z|s|3] [--ass-dir DIR] [--audio-asset-dir DIR]
#
# Requirements: bash, curl, tar, sha256sum, node (>= 18), rustup. Everything
# else is pinned below and fetched once into $RP_TOOL_CACHE
# (default ~/.cache/rustplayer-webtv-tools), verified by SHA-256:
#   * Rust nightly $NIGHTLY with rust-src (for -Zbuild-std): the TVs need MVP
#     wasm, and current std is prebuilt with sign-ext / bulk-memory /
#     non-trapping-fptoint / reference-types;
#   * wasm-bindgen CLI = the wasm-bindgen version in Cargo.lock (checked);
#   * binaryen wasm-opt, run with --mvp-features (it must not add post-MVP
#     opcodes, which it does with its default feature set).
# Overrides (e.g. on a dev box): WASM_BINDGEN=/path/to/wasm-bindgen,
# WASM_OPT=/path/to/wasm-opt, NIGHTLY=nightly-YYYY-MM-DD.
set -euo pipefail

PROFILE=release
OPT=z
ASS_DIR=""
AUDIO_ASSET_DIR=""
while [ $# -gt 0 ]; do
  case "$1" in
    --dev) PROFILE=dev ;;
    --opt) OPT="$2"; shift ;;
    --ass-dir) ASS_DIR="$2"; shift ;;
    --audio-asset-dir) AUDIO_ASSET_DIR="$2"; shift ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done

NIGHTLY="${NIGHTLY:-nightly-2026-12-18}"   # rustc 1.102.0-nightly (781473635 2026-12-17)
WASM_BINDGEN_VERSION=0.2.130
WASM_BINDGEN_URL="https://github.com/wasm-bindgen/wasm-bindgen/releases/download/${WASM_BINDGEN_VERSION}/wasm-bindgen-${WASM_BINDGEN_VERSION}-x86_64-unknown-linux-musl.tar.gz"
WASM_BINDGEN_SHA256=9687f3bb551b9f66f37ed32a40d7913a00f7962db653054e56857bc306c3227f
BINARYEN_VERSION=124
BINARYEN_URL="https://github.com/WebAssembly/binaryen/releases/download/version_${BINARYEN_VERSION}/binaryen-version_${BINARYEN_VERSION}-x86_64-linux.tar.gz"
BINARYEN_SHA256=0290c3779fedf592b8da0ded3032ff55c41a2b7bfa2d6bf7b7bac6f0e6e28963

HERE="$(cd "$(dirname "$0")" && pwd)"
WEBTV="$(dirname "$HERE")"
ROOT="$(cd "$WEBTV/../.." && pwd)"
DIST="$WEBTV/player-dist"
CACHE="${RP_TOOL_CACHE:-$HOME/.cache/rustplayer-webtv-tools}"
mkdir -p "$CACHE"

# --- pinned tools -------------------------------------------------------------
fetch() { # url sha256 dest
  local url="$1" want="$2" dest="$3"
  if [ ! -f "$dest" ]; then
    echo "fetching $url"
    curl -fL --retry 3 -o "$dest.part" "$url"
    mv "$dest.part" "$dest"
  fi
  local got
  got="$(sha256sum "$dest" | cut -d' ' -f1)"
  if [ "$got" != "$want" ]; then
    echo "error: $dest has sha256 $got, expected $want" >&2
    rm -f "$dest"
    exit 1
  fi
}

lock_version="$(awk '/^name = "wasm-bindgen"$/{getline; gsub(/version = |"/,""); print; exit}' "$ROOT/Cargo.lock")"
if [ "$lock_version" != "$WASM_BINDGEN_VERSION" ]; then
  echo "error: Cargo.lock has wasm-bindgen $lock_version, this script pins the CLI at $WASM_BINDGEN_VERSION — bump both" >&2
  exit 1
fi

if [ -z "${WASM_BINDGEN:-}" ]; then
  fetch "$WASM_BINDGEN_URL" "$WASM_BINDGEN_SHA256" "$CACHE/wasm-bindgen-$WASM_BINDGEN_VERSION.tar.gz"
  dir="$CACHE/wasm-bindgen-$WASM_BINDGEN_VERSION"
  if [ ! -x "$dir/wasm-bindgen" ]; then
    mkdir -p "$dir"
    tar -xzf "$CACHE/wasm-bindgen-$WASM_BINDGEN_VERSION.tar.gz" -C "$dir" --strip-components=1
  fi
  WASM_BINDGEN="$dir/wasm-bindgen"
fi
if [ -z "${WASM_OPT:-}" ] && [ "$PROFILE" = release ]; then
  fetch "$BINARYEN_URL" "$BINARYEN_SHA256" "$CACHE/binaryen-$BINARYEN_VERSION.tar.gz"
  dir="$CACHE/binaryen-version_$BINARYEN_VERSION"
  if [ ! -x "$dir/bin/wasm-opt" ]; then
    tar -xzf "$CACHE/binaryen-$BINARYEN_VERSION.tar.gz" -C "$CACHE"
  fi
  WASM_OPT="$dir/bin/wasm-opt"
fi
"$WASM_BINDGEN" --version

rustup toolchain install "$NIGHTLY" --profile minimal --component rust-src --target wasm32-unknown-unknown >/dev/null

# --- wasm ---------------------------------------------------------------------
build_wasm() { # package lib-name out-dir out-name
  local pkg="$1" lib="$2" out="$3" name="$4"
  local flags=(--lib -p "$pkg" --target wasm32-unknown-unknown -Zbuild-std=std,panic_abort)
  local sub=debug
  if [ "$PROFILE" = release ]; then flags+=(--release); sub=release; fi
  (
    cd "$ROOT"
    # RUSTFLAGS replaces .cargo/config.toml's target rustflags: repeat the cfg.
    export RUSTFLAGS="--cfg=web_sys_unstable_apis -C target-cpu=mvp"
    if [ "$PROFILE" = release ]; then
      export CARGO_PROFILE_RELEASE_OPT_LEVEL="$OPT" CARGO_PROFILE_RELEASE_LTO=true \
        CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 CARGO_PROFILE_RELEASE_DEBUG=false CARGO_PROFILE_RELEASE_PANIC=abort
    fi
    cargo "+$NIGHTLY" build "${flags[@]}"
  )
  rm -rf "$out"
  mkdir -p "$out"
  "$WASM_BINDGEN" "$ROOT/target/wasm32-unknown-unknown/$sub/$lib.wasm" \
    --target no-modules --out-dir "$out" --out-name "$name"
  local wasm="$out/${name}_bg.wasm"
  local before
  before=$(stat -c %s "$wasm")
  if [ "$PROFILE" = release ]; then
    "$WASM_OPT" "$wasm" --mvp-features -Oz --strip-debug --strip-producers -o "$wasm.opt"
    mv "$wasm.opt" "$wasm"
  fi
  echo "$name: $before -> $(stat -c %s "$wasm") bytes"
  node "$HERE/scripts/check-js-es2017.mjs" "$out/$name.js" --fix
  node "$HERE/scripts/check-wasm-mvp.mjs" "$wasm"
}

build_wasm bridge-webtv rustplayer_webtv "$DIST/pkg" rustplayer_webtv
# The ASS renderer, a second module loaded in a Worker on the first ASS track
# (built on its own: the main module above has the player's ass-render off).
build_wasm webtv-ass rustplayer_webtv_ass "$DIST/pkg-ass" rustplayer_webtv_ass
mv "$DIST/pkg-ass/rustplayer_webtv_ass.js" "$DIST/pkg-ass/rustplayer_webtv_ass_bg.wasm" "$DIST/pkg/"
rm -rf "$DIST/pkg-ass"
build_wasm webtv-selftest webtv_selftest "$DIST/selftest/pkg" webtv_selftest

# --- JS, manifests, assets ------------------------------------------------------
cp "$HERE"/js/* "$DIST/"
cp "$WEBTV"/player-test/* "$DIST/"
cp "$WEBTV"/selftest/js/* "$DIST/selftest/"
for f in polyfills.js rustplayer-webtv.js demo.js test.js selftest/selftest.js; do
  node "$HERE/scripts/check-js-es2017.mjs" "$DIST/$f"
done

if [ -n "$ASS_DIR" ]; then
  mkdir -p "$DIST/assets"
  cp "$ASS_DIR"/*.ass "$DIST/assets/"
fi

if [ -n "$AUDIO_ASSET_DIR" ]; then
  mkdir -p "$DIST/audio-asset"
  cp "$AUDIO_ASSET_DIR"/* "$DIST/audio-asset/"
fi

VERSION="$(date -u +%Y%m%d-%H%M%S)"
DIST="$DIST" VERSION="$VERSION" node - <<'EOF'
const fs = require('fs');
const path = require('path');
const dist = process.env.DIST, version = process.env.VERSION;
const write = (f, o) => fs.writeFileSync(path.join(dist, f), JSON.stringify(o, null, 2));
const common = ['version.js', 'polyfills.js', 'pkg/rustplayer_webtv.js', 'rustplayer-webtv.js'];
const manifest = (styles, scripts) => ({ version, remoteLog: true, devReloadMs: 2000, styles, scripts });
fs.writeFileSync(path.join(dist, 'version.js'), `window.RP_BUNDLE_VERSION = '${version}';\n`);
fs.writeFileSync(path.join(dist, 'selftest/version.js'), `window.RP_BUNDLE_VERSION = '${version}';\n`);
write('manifest.json', manifest(['test.css'], [...common, 'test.js']));
write('manifest-demo.json', manifest(['demo.css'], [...common, 'demo.js']));
write('selftest/manifest.json', manifest([], ['version.js', 'pkg/webtv_selftest.js', 'selftest.js']));
const assets = path.join(dist, 'assets');
if (fs.existsSync(assets)) {
  const list = fs.readdirSync(assets).filter((f) => f.endsWith('.ass')).map((file) => ({
    file,
    lang: /\.(CZE|CES|CS)\./i.test(file) ? 'cs' : /\.(ENG|EN)\./i.test(file) ? 'en' : 'und',
    label: file.replace(/\.ass$/i, ''),
  }));
  fs.writeFileSync(path.join(assets, 'index.json'), JSON.stringify(list, null, 2));
}
EOF
echo "built $DIST, version $VERSION"

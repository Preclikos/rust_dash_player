# rust_dash_player

Cross-platform encrypted DASH video player in Rust.
Targets: Windows, Linux, macOS, Android, iOS.

Hardware decode on every platform, ClearKey CENC, bandwidth-EWMA ABR
with make-before-break switches, WebVTT subtitles, and a full HDR
stack: HDR10 / HDR10+ / Dolby Vision play **natively** on Android via
the direct MediaCodec→Surface mode (dynamic metadata reaches the
display), and tonemap faithfully to SDR everywhere else via an exact
port of FFmpeg's `tonemap_opencl` mobius pipeline.

For workspace layout, source map, decoder pipeline, device quirks and
the `Player` API sketch see [`ONBOARDING.md`](ONBOARDING.md). For the
host-integration contract (embedding, events, error/retry semantics,
HDR controls) see [`PLAYER_INTEGRATION.md`](PLAYER_INTEGRATION.md).
For the tonemap specifically see
[`player/HDR_TONEMAP.md`](player/HDR_TONEMAP.md).

---

## Quick start (desktop: Windows / Linux / macOS)

The player links against FFmpeg's `libav*` family on desktop targets.
Distro packages and prebuilt bundles (apt, Homebrew, BtbN) move at
different rates and have broken our build before — most recently when
FFmpeg 8.1.x backports added enum variants `ffmpeg-next 8.1.0`'s
non-exhaustive match arms didn't cover. The fix is to build a
known-good FFmpeg locally with the script bundled in this repo, then
point cargo at it.

Downstream hosts that ship their own FFmpeg build should mirror this script
in their release pipeline. Keep both in sync if you change codec / hwaccel
selection — this one is the canonical version since the requirements
are dictated by what the player crate calls into.

### 1. Pre-requisites

| Platform | Install |
|---|---|
| **Linux** | `gcc make nasm pkg-config curl xz-utils libva-dev clang libclang-dev` |
| **Windows** | msys64 with `mingw-w64-x86_64-toolchain` + `mingw-w64-x86_64-nasm` + `pkg-config` + `make`; rustup gnu toolchain (`rustup toolchain install stable-x86_64-pc-windows-gnu`) |
| **macOS** | Xcode CLI tools (`xcode-select --install`), `brew install nasm pkg-config` |

Set `LIBCLANG_PATH` to wherever `libclang` lives:
- Windows: `C:\msys64\mingw64\bin`
- Linux: `/usr/lib/llvm-18/lib` (adjust to installed version —
  `find /usr/lib -name "libclang.so*"`)
- macOS: usually auto-detected via Xcode

### 2. Build FFmpeg locally

One script decides the FFmpeg version and configuration for every build —
local, the player's CI, the iOS xcframework and the desktop hosts' release
pipelines:

```bash
# from repo root
./player/scripts/build-ffmpeg.sh linux             # or macos-arm64 / macos-x64
```

It downloads FFmpeg 8.1.4 from ffmpeg.org (checked against its SHA-256),
configures the minimal feature set the player uses, and installs into
`$FFMPEG_CACHE/ffmpeg-8.1.4-r1/<platform>` (`FFMPEG_CACHE` defaults to
`player/vendor`). A finished build carries a `.build-complete` stamp and is
reused; an interrupted one is redone. Versions sit side by side, so moving
between player versions never rebuilds over another one.

**Windows** builds use a pinned prebuilt of the same version instead (no
bash toolchain needed), same layout and stamp:

```powershell
player\scripts\ffmpeg-windows.ps1 -PrintEnv
```

### 3. Point cargo at the build

Both scripts print the build environment: `FFMPEG_DIR` (ffmpeg-sys-next
takes headers and libraries from there), `PKG_CONFIG_PATH`, the library
path and, on Linux/macOS, `RUSTFLAGS` with the build's directory first on
the link line plus an rpath to it — a system FFmpeg in `/usr/lib` must not
win the link.

```bash
# Linux / macOS: export everything it prints
eval "$(./player/scripts/build-ffmpeg.sh linux --print-env | sed 's/^/export /')"
```

```powershell
# Windows
player\scripts\ffmpeg-windows.ps1 -PrintEnv | ForEach-Object {
    $k, $v = $_ -split '=', 2
    if ($k -eq 'PATH+') { $env:PATH = "$v;$env:PATH" } else { Set-Item "env:$k" $v }
}
```

A packaged app that ships the libraries next to its binary passes the
rpath it needs: `--rpath '$ORIGIN'` (Linux) or `--rpath '@executable_path'`
(macOS).

### 4. Build + smoke test

```bash
cargo build -p player

# Verify the linked FFmpeg has every codec / parser / hwaccel the
# player calls into. Each assert failure points back at the line in
# scripts/build-ffmpeg.sh that controls it. Runs in <1 s.
cargo test  -p player --test ffmpeg_smoke
```

The smoke test asserts:

- `av_version_info()` is the vendored major, 8.x (catches a system FFmpeg winning the link)
- `avcodec_find_decoder_by_name` succeeds for `h264`, `hevc`, `aac`, `ac3`, `eac3`
- `av_parser_init` opens parsers for `h264`, `hevc`, `aac`, `ac3`
- `av_hwdevice_iterate_types` exposes the platform's hwaccel (VAAPI on Linux,
  D3D11VA on Windows, VideoToolbox on macOS)

If you ever change `--enable-decoder` / `--enable-parser` / `--enable-hwaccel`
lines in `build-ffmpeg.sh`, also update `ffmpeg_smoke.rs` so the assertions
match the new set.

### 5. Run the desktop app

```bash
cargo run -p app -- <DASH manifest URL>
```

---

## What the player actually uses from FFmpeg

This is what `build-ffmpeg.sh` enables — anything else is `--disable-everything`.

| Surface | Modules | Notes |
|---|---|---|
| Decoders `h264 hevc` | `decoders/ffmpeg_hw.rs` | Software fallback. HW paths use D3D11VA / VAAPI / VTDecompressionSession / MediaCodec instead. |
| Decoders `aac ac3 eac3` | `decoders/ffmpeg_audio.rs` | macOS uses FFmpeg for audio (AudioToolbox AAC mis-handles packetized AUs). iOS/Android use native decoders. |
| Parsers `h264 hevc aac ac3` | `parsers/mp4.rs` + decoder front-ends | NALU/AU split. |
| Hwaccels `d3d11va dxva2` | Windows | DXVA2 bundled because some internal helpers cross-reference it. |
| Hwaccel `vaapi` | Linux | Needs `libva-dev` at FFmpeg configure + `libva.so.2` at runtime. |
| Hwaccels `h264_videotoolbox hevc_videotoolbox` | macOS | Player uses VT directly, but these stay enabled for the software path. |
| `libswresample` | `renderers/audio.rs` | Audio resample to cpal's preferred rate. |
| `libavformat`, `libavfilter` | — | Linked (ffmpeg-next default features) but unused — the player has its own MP4/DASH demuxer and runs no filter graphs. |

No external codec libs (x264/x265/dav1d/aom/vpx). Bundle stays
~5–10 MB of shared objects per platform.

---

## FFmpeg log forwarding

```rust
use player::{LogLevel, set_log_level};

set_log_level(LogLevel::Warning);  // call once at startup, before Player::new
```

Routes libav* diagnostics through the `log` crate with `target: "ffmpeg"`,
so `RUST_LOG=ffmpeg=debug` enables FFmpeg traces independently of the
player's own logs. Idempotent — re-calling only changes the verbosity
threshold. No-op stub on iOS / Android (no ffmpeg-sys-next there).

---

## Mobile builds

Android doesn't link FFmpeg at all — video and audio both go through
NDK `MediaCodec`, so you can skip the local FFmpeg build entirely for
Android work. iOS decodes **video** natively (`VTDecompressionSession`)
but uses FFmpeg for **audio** (AudioToolbox's AAC decoder mishandles
packetised access units), so iOS builds need the FFmpeg setup like
macOS does.

- Android: `ONBOARDING.md` → "Android build" (quick) or
  `platform/android/android/README.md` (gradle details)
- iOS: `examples/ios/build_sim.sh` for the simulator xcframework build

## Releasing

`scripts/release.sh --wait-and-bump-ios` (bash: Git Bash, macOS, Linux;
`release.ps1` wraps it) — one shared version line for android/ios/web,
tagged together, gated on a green conformance run for the commit. Details,
the gate's rules and how to run conformance locally: `docs/RELEASING.md`.

---

## When the FFmpeg version moves

1. In `player/scripts/build-ffmpeg.sh`: `FFMPEG_VERSION` and
   `FFMPEG_SHA256` (from https://ffmpeg.org/releases/). Check `./configure
   --help` of the new version against the flags the script passes — a
   removed option fails configure (FFmpeg 8 dropped `postproc`).
2. In `player/scripts/ffmpeg-windows.ps1`: the same version, a matching
   prebuilt archive and its SHA-256.
3. `EXPECTED_MAJOR` in `player/tests/ffmpeg_smoke.rs` on a major change.
4. `ffmpeg-sys-next` generates its bindings from the installed headers at
   build time; check the pinned version still builds against them (see the
   comment on it in `player/Cargo.toml`).

Every cache then builds the new version once; the old one stays for hosts
still pinned to an older player.


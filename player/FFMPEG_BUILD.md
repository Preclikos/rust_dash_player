# Building FFmpeg locally for player development

The player crate links against FFmpeg's `libav*` family on Windows,
Linux, and macOS. System packages (`libavcodec-dev`, BtbN releases,
Homebrew bottles) move at different rates per distro and Homebrew tap,
which has bitten us before — see the IAMF / DYNAMIC_HDR_SMPTE_2094_APP5
non-exhaustive enum break when Linux CI's system FFmpeg jumped past
ffmpeg-next's match arms.

To avoid that, build a known-good FFmpeg locally with the same minimal
config a desktop host release pipeline ships. The smoke tests
in `player/tests/ffmpeg_smoke.rs` then verify that build still contains
everything the player calls into — so regressions are caught here, not
two repos downstream during a release.

Downstream hosts that build their own FFmpeg should mirror
`player/scripts/build-ffmpeg.sh`. Keep them in sync if you
change codec or hwaccel selection.

## What the player needs from FFmpeg

| Surface       | What it's for                                  |
|---------------|------------------------------------------------|
| **Decoders**  | `h264`, `hevc` — software video fallback (HW paths exist via VideoToolbox/MediaCodec/D3D11VA/VAAPI). `aac`, `ac3`, `eac3` — audio on Win/Linux + macOS (macOS native AudioToolbox AAC mis-behaves on packetized input). |
| **Parsers**   | `h264`, `hevc`, `aac`, `ac3` — drive the NALU/AU split for the decode loop. |
| **Hwaccels**  | `d3d11va` + `dxva2` (Windows), `vaapi` (Linux), `videotoolbox` (macOS). |
| **Other libs**| `libswresample` for audio resample; `libavformat`/`libavfilter` are linked (ffmpeg-next defaults) but the player has its own MP4/DASH demuxer and runs no filter graphs. |

External codec libs (x264/x265/dav1d/aom/vpx) are NOT enabled — only
FFmpeg's built-in decoders. Keeps the build self-contained and the
bundle ~5–10 MB per platform.

## Pre-requisites

```text
linux:    gcc, make, nasm, pkg-config, curl, xz-utils, libva-dev, clang/libclang-dev
windows:  msys64 with mingw-w64-x86_64-toolchain + mingw-w64-x86_64-nasm
          + pkg-config + make; rustup gnu toolchain (cargo +stable-x86_64-pc-windows-gnu)
macos:    Xcode CLI tools (clang, make), brew install nasm pkg-config
```

Set `LIBCLANG_PATH` to wherever `libclang` lives on your machine — on
Windows that's typically `C:\msys64\mingw64\bin`; on Linux something
like `/usr/lib/llvm-18/lib`.

## Build

```bash
# from player/ — pick your platform:
./scripts/build-ffmpeg.sh linux
./scripts/build-ffmpeg.sh macos-arm64
./scripts/build-ffmpeg.sh macos-x64
./scripts/build-ffmpeg.sh ios-arm64        # static, audio-only (also ios-sim-*)
```

The build lands in `$FFMPEG_CACHE/ffmpeg-<version>-r<rev>/<platform>`
(`FFMPEG_CACHE` defaults to `player/vendor`) and is reused once its
`.build-complete` stamp exists. CI keeps `FFMPEG_CACHE` outside the checkout
(`$HOME/.cache/rustplayer-ffmpeg`).

Windows uses `scripts/ffmpeg-windows.ps1`: a pinned prebuilt of the same
version (LGPL shared, d3d11va/dxva2), same layout and stamp. Building from
source under msys64 still works (`build-ffmpeg.sh windows`, into
`windows-x64-msys`).

## Point cargo at the build

```bash
eval "$(./scripts/build-ffmpeg.sh linux --print-env | sed 's/^/export /')"
cargo build -p player
```

`--print-env` prints `FFMPEG_DIR`, `FFMPEG_LIB`, `PKG_CONFIG_PATH`, the
library path and `RUSTFLAGS` (the build's `-L` first, so a system FFmpeg
cannot win the link, plus an rpath: `--rpath prefix` by default, or e.g.
`'$ORIGIN'` / `'@executable_path'` for a package shipping the libraries
next to its binary). On Windows: `scripts\ffmpeg-windows.ps1 -PrintEnv`
(or `-GithubEnv` in a workflow).

## Run the smoke test

Same env vars as the build, then:

```bash
cargo test -p player --test ffmpeg_smoke
```

The test exercises `avcodec_find_decoder_by_name`, `av_parser_init`,
and `av_hwdevice_iterate_types` for the codecs/parsers/hwaccels
above. If any go missing — e.g. a future FFmpeg drops `eac3` from
defaults, or you forget `--enable-vaapi` on the rebuild — the test
fails with a pointer back to `scripts/build-ffmpeg.sh`.

`player/vendor/` is gitignored — local artefacts only.

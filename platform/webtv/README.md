# platform/webtv — the player on web-based TVs (Samsung Tizen, LG webOS)

One build for every TV whose apps are web pages; the host app picks the
platform. (Android TV uses `platform/android`.) The limits below come from
the oldest supported engine, Samsung's.

Samsung TVs from 2017-2019 run Chromium 56-63 on 32-bit ARM: no WebCodecs,
no WebGPU, no AudioWorklet. The engine plays there through **Media Source
Extensions + EME ClearKey** (`player::mse`): it keeps manifest, link
resolution (`intercept`), licences (raw keys, `resolveKey`, wrapped licence
v2), ABR, buffering and subtitles, and appends the original fMP4 to a
`<video>` element that decrypts, decodes and keeps A/V in sync.

| directory | what |
|---|---|
| `player/` | `bridge-webtv` (wasm-bindgen shell, `WebTvPlayer`), the JS API (`js/rustplayer-webtv.js`, global `RustPlayerWebTv`), a minimal demo, build scripts and the wasm/JS checkers |
| `player-test/` | the test app: stream picker, transport, track/style menu, HUD, automated scenario run with a JSON report |
| `ass/` | the ASS renderer as a second module (`rustplayer_webtv_ass`), loaded into a Worker on the first ASS track — the main module is built with the player's `ass-render` feature off, halving its code (and its compile time on a TV) |
| `selftest/` | toolchain self-test for a TV's engine (integer/float/formatting/memory checks against native results) |
| `player-dist/` | build output (git-ignored) — the directory the TV shell loads as `RP_BASE` |

## Building

```
platform/webtv/player/build.sh  [--dev] [--opt z|s|3] [--ass-dir DIR]   # Linux / CI
platform/webtv/player/build.ps1 [-Profile dev] [-OptLevel z|s|3] [-AssDir DIR]   # Windows
```

Both produce the same `player-dist/`. Requirements: rustup, node ≥ 18, and
on Linux curl, tar, sha256sum. Pinned and fetched by `build.sh` into
`$RP_TOOL_CACHE` (default `~/.cache/rustplayer-webtv-tools`), verified by
SHA-256:

| tool | pin | why |
|---|---|---|
| Rust | `nightly-2026-12-18` + `rust-src` | `-Zbuild-std` with `-C target-cpu=mvp`: the prebuilt std uses sign-ext, bulk memory, non-trapping float-to-int and reference types, none of which Chromium 63 has |
| wasm-bindgen CLI | 0.2.130 (= `Cargo.lock`; the script fails on a mismatch) | GitHub release, x86_64 musl |
| binaryen `wasm-opt` | version_124 | run only with `--mvp-features`: with its default feature set it *adds* sign-ext opcodes |

`build.ps1` uses wasm-pack (which fetches the same wasm-bindgen) and the
wasm-opt wasm-pack caches.

Every build then runs:

- `scripts/check-wasm-mvp.mjs` — decodes every instruction of the module and
  fails on any post-MVP opcode, section or segment form;
- `scripts/check-js-es2017.mjs --fix` on the glue — rewrites what
  wasm-bindgen emits that Chromium 63 cannot run (`?.` on a regex match; the
  memory-view cache keyed on `byteLength === 0`, which assumes `memory.grow`
  detaches the old buffer — on 32-bit ARM V8 keeps it alive with stale
  contents) and fails on any other post-ES2017 syntax.

## Not supported: Tizen 4.0 and older

Tizen 4.0 (2018 models, Chromium 56) has no WebAssembly, so the engine
cannot run there. A wasm2js build would be the route if that is ever
needed; it is not part of this platform.

## TV specifics the code relies on

- `memory.grow` copies the whole heap on 32-bit ARM: the build's global
  allocator grows in ≥ 4 MiB chunks (`player/src/alloc.rs`).
- Appending already buffered time stalls Tizen's MSE for good: the engine
  only appends at the buffered end; manual switches rebuild the
  MediaSource. `SourceBuffer.changeType` does not exist.
- Negative timestamps after `timestampOffset` make Chrome drop video up to
  the next keyframe: edit lists are applied with a forward shift.
- An audio decode error (an MSE implementation can claim support it does
  not have) drops that audio representation and playback continues on
  another at the same position. No user-agent checks anywhere. Dolby Vision p7/8 plays as its HEVC Main10 base layer.
- The platform pauses the `<video>` when the app is hidden and resumes it on
  return, with JS frozen meanwhile; the engine follows the element and its
  timers skip hidden time.
- Seeks land on the previous keyframe; read the position back from the player.
- The compiled module cannot be stored in IndexedDB (DataCloneError on the
  2019 TV): the compile happens at every start, so the main module is kept
  small (ASS lives in the second module).
- The host gates code requests by a token the page's fetch/XHR hook
  appends: the ASS worker's script and wasm are fetched on the page and the
  Worker runs from a Blob URL (`RustPlayerWebTv.startAssWorker`), never
  `new Worker(url)` / `importScripts`.

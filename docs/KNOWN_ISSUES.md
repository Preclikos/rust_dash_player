# Known issues

What is still open, unverified, or depends on the host app doing its part.
Each item was checked against the code; anything clearly fixed is not listed
(see `PITFALLS.md` for those). Remove an item when it is closed.

## Host contracts (the integrator must honour these)

These are not bugs in the player, but breaking them reproduces old bugs.

| Contract | Why | Where |
| --- | --- | --- |
| **Stop before leaving.** Call `Player::stop().await` and await the `play()` handle (Android: `RustPlayer.release()`, iOS: the wrapper's teardown) before starting another player. | Dropping a `JoinHandle` detaches the task; a second `start` without a stop runs two pipelines and plays audio in the background. | `player/src/player/mod.rs` (`stop`), `bridge/src/bridge.rs` (`orchestrate`) |
| **Detach surfaces in `surfaceDestroyed`.** Call `setOverlaySurface(null)` and `setVideoSurface(null)`, hand the new surfaces over in `surfaceCreated`, then `setSize`. | The player holds its own window ref, but it keeps drawing into a destroyed window (picture never returns) and AFR targets it. | `RustPlayer.kt` (`setVideoSurface`, `setOverlaySurface`) |
| **Centre the video plane** (aspect-fit, `Gravity.CENTER`). | Subtitles are placed on the full overlay surface or on a centred aspect-fit picture; the player does not know where the host put the plane. | `player/src/subtitle_style.rs` (`SubtitleAnchor`) |
| **Overlay z-order above any opaque window background.** | A `MediaOverlay` overlay can be covered in the letterbox bar, where cues sit by default. | host layout |
| **Pass the bottom safe inset.** | TV overscan crops the bottom 5–8 %; without an inset the default 8 % padding may still be cut on some panels. | `setSubtitleSafeInsetBottom`, `Player::set_subtitle_safe_insets` |
| **Report display timing** and re-report after an AFR mode switch (Android direct mode). | Release stamps snap to the vsync grid; with unknown timing the lead falls back to 50 ms and stutter can return. | `RustPlayer.kt` (`setDisplayTiming`), `player/src/present_lead.rs` |
| **iOS: call `syncVideoLayerFrame()` from `layoutSubviews`** when the render layer is re-laid out without a `setSize` (rotation, split view). | iOS layers have no autoresizing; the direct-mode video layer stays at the old frame. | `platform/ios/packaging/Sources/RustPlayer/RustPlayer.swift` |
| **Choose languages at start, not after.** Pass `preferredAudioLang` / `preferredSubtitleLang` to `start`. | Selecting audio after playback starts is a seek-rebuild; on a resume it can stall direct-mode decode. | `RustPlayer.start`, `StartConfig` |
| **Provider hooks may block, but must return.** `onRequest`/`resolveKey` run on the blocking pool. | A hook that never returns stalls that request until the segment retry budget runs out. | `platform/android/src/lib.rs` |

## Windows Vulkan: validation warning on the D3D11 import wait

With the Vulkan validation layer installed, rendering D3D11VA frames on
Vulkan (`--vulkan`, a desktop host's Vulkan option) logs
`VUID-vkQueueSubmit-pWaitSemaphores-03238` about once per second: a
submit waits on wgpu's relay semaphore, which depends on the timeline
wait for the decoder's copy fence (`Queue::add_wait_semaphore`) before
that fence value is signalled. Frames render correctly and DX12 is not
affected (wgpu 29 and 30 alike). Where: `video_directx.rs`
(`VulkanImportPool`).

## GPUs without OpenGL ES 3.0 play without a GPU (Android)

The Android renderer runs on wgpu's GL backend, which needs OpenGL ES 3.0.
GLES 2.0-only GPUs (Mali-450 / Utgard, found in older Amlogic TV boxes such
as the Mi Box 4 / Mi Box S on Android 9) expose no adapter. Check a device
with `adb shell dumpsys SurfaceFlinger | grep -i GLES`.

- **With a video Surface** (`RustPlayer.start(..., video = surface, ...)`,
  the production direct mode) the player runs without a GPU: MediaCodec
  renders the picture into the video Surface, and subtitles (SRT, VTT and
  ASS) are composited by the CPU into the overlay window. Logged as
  `no GPU renderer ...; playing without a GPU`.
- **Without a video Surface** the picture itself would need the GPU:
  `start` reports `onError("gpu_unsupported", detail)` and `isStarted`
  stays false. Show an "unsupported device" message or use another player.

Limits of the GPU-less mode: no GLES picture path (detaching the video
Surface leaves the picture black until it is back), no in-player tonemap
(direct mode hands HDR to the display anyway), and animated ASS (karaoke,
moves) is composited on the CPU every frame, which has not been measured on
a GLES 2.0 box. The mode was verified on a Google TV Streamer with the GPU
renderer forced off, not on a Mali-450 device.

## Decoder-capability pruning: what it cannot see

`prepare()` removes the video representations the decoder refuses (see
`docs/PITFALLS.md`). Gaps:

- **Windows, Intel UHD:** the driver creates a D3D11 decoder at any size up
  to the texture limit (16384), so only the codec profile is checked there
  (an HEVC Main10 rung on a GPU without Main10 is removed; a too-large rung
  is not).
- **Apple:** no probe; VideoToolbox falls back to software decoding.
- **Audio:** not probed.

## Android request filter has no method or body

- **What:** Android's `RustPlayerProvider.PreparedRequest` carries `url` and
  `headers` only. The core `player::net::PreparedRequest` and the iOS boundary
  also carry `method` and `body`.
- **Impact:** an Android host cannot turn a request into a POST or replace a
  licence request body through the filter. Header and URL rewriting work.
- **Where:** `platform/android/android/rustplayer/.../RustPlayerProvider.kt`,
  the JNI mapping in `platform/android/src/lib.rs` (`..Default::default()`).
- **Next:** extend the Kotlin data class with `method: String?` and
  `body: ByteArray?` (defaulted, source compatible) and map them in JNI.

## iOS request filter: header on the wire not tested

- **What:** the iOS completion carries headers, method and body and builds, but
  no test proves a header set in the Swift provider reaches the HTTP request.
- **Impact:** a regression in the C marshalling (flat header array, string
  lifetimes) would silently drop auth headers again.
- **Where:** `platform/ios/src/lib.rs` (`rustplayer_intercept_complete`),
  `RustPlayer.swift` (`interceptCallback`).
- **Next:** a generic test provider returning `X-Test: 1` against a local echo
  server, asserting the header for the manifest request.

## A/V sync on Android devices not measured independently

- **What:** the flush-boundary / absolute-timeline fix was verified by the
  desktop conformance harness, which measures lip-sync from content. On Android
  (PCM AudioTrack and HDMI passthrough) there is no equivalent measurement;
  only the engine's own gauges and listening.
- **Impact:** a constant offset on device would go unnoticed by the drift
  gauge. An early passthrough build showed a constant ~110 ms (audio behind
  video) on an HDMI AVR; whether the later presented-position clock removed it
  has not been measured.
- **Where:** `player/src/av_sync.rs`, `player/src/player/clock.rs`,
  `renderers/audio/audio_track_pcm.rs`, `renderers/audio/audio_passthrough.rs`.
- **Next:** on a device, check `[audio-pcm] flush boundary … X ms of previous
  audio still queued` and `[vsync gen N] first frame pts=… target=…` after seeks
  and audio switches; longer term, HDMI capture of the conformance asset
  (phase 2 conformance).

## Passthrough edge cases

- **EC-3 fallback when the bitstream sink cannot be built.** If
  `AudioTrackSink::new` fails, the pipeline decodes E-AC-3 to PCM instead. That
  path was flaky in early testing (`queue_input ErrorUnknown` from MediaCodec)
  and has not been re-tested. Where: `player/src/player/mod.rs` (passthrough
  engage), `decoders/mediacodec_audio.rs`. Next: force the sink to fail on a
  device and play an EC-3-only stream.
- **Windows passthrough has not been heard on a receiver.** The IEC 61937 bursts
  are byte-identical to FFmpeg's `spdif` muxer for an Atmos track, but no HDMI
  receiver was at hand. Next: `cargo test -p player --lib passthrough_probe --
  --ignored --nocapture` with the receiver as the default device (which formats
  it takes, the clock), then play an Atmos track and check the receiver's display
  and lip-sync (its decoding delay is not known to the player).
- **Silent access units before Atmos carry no Atmos.** A receiver may switch from
  5.1 to Atmos when the real audio begins; not heard yet.
- **Audible output on a real AVR** was inferred from a moving playback head,
  not confirmed by listening, in the original verification. Next: confirm by
  ear on a receiver when one is at hand.

## Google TV Streamer audio HAL wedge (outside the player)

- **What:** the box's MediaTek / Dolby MS12 output pipeline sometimes stops
  consuming audio box-wide for long periods; every new track is dead on
  arrival, a reboot does not clear it immediately. Trigger not pinned (an idle
  period seems to help; continuous force-stop/start may hold it).
- **Impact:** silent playback. The PCM sink's surrender layer keeps video at
  realtime and retries a fresh track every 30 s, so audio returns on its own.
- **Where:** `renderers/audio/audio_track_pcm.rs` (`check_stall`, surrender).
- **Next:** nothing app-side beyond the existing defence; record the trigger if
  it is ever reproduced on demand.

## Amlogic decoder dies across Home

- **What:** on the Mi TV Stick (Amlogic) the codec sometimes fails after Home
  and return (`dequeueInputBuffer -10000` or an input-buffer stall).
- **Impact:** a short stall; the supervisor rebuilds the pipeline and playback
  recovers. Root cause not investigated.
- **Where:** `decoders/mediacodec.rs`, `player/src/player/supervisor.rs`.
- **Next:** capture an unfiltered logcat around the Home transition to see
  whether the codec is reclaimed by the system or released by the surface
  teardown.

## Blocking MediaCodec calls in async tasks

- **What:** the Android MediaCodec dequeue loops block inline inside async
  tasks; a worker-thread floor of 6 keeps headroom.
- **Impact:** latent starvation risk on low-core devices if more blocking work
  lands on the runtime.
- **Where:** `decoders/mediacodec.rs`, `decoders/mediacodec_audio.rs`,
  runtime setup in `platform/android/src/lib.rs`.
- **Next:** move each decoder onto a dedicated thread (or one
  `spawn_blocking` per decoder lifetime). Not per-call `block_in_place`: that
  was measured worse.

## Direct-mode vsync snapping skips pulldown cadences

- **What:** release stamps snap to the vsync grid only for whole-vsync
  cadences; 24p on a 60 Hz display (3:2 pulldown) stays unsnapped.
- **Impact:** the phase-crawl stutter can still occur when AFR is off or the
  display refuses a 24 Hz mode.
- **Where:** `player/src/present_lead.rs`.
- **Next:** measure with `dumpsys SurfaceFlinger --latency` on a 60 Hz panel
  before deciding whether pulldown needs its own snapping.

## Intel Iris Xe: light box behind transparent images (DX12)

- **What:** in an in-app host on DX12 (BlackZoneDesktop, Slint/FemtoVG), a
  light box sometimes shows where an image is transparent — subtitles and a
  static logo alike — mostly when system RAM is nearly full.
- **Seen on:** one Intel Iris Xe machine. Not reproduced on Intel UHD
  (Raptor Lake, Xe-LP, driver 32.0.101.7088), even with RAM under 512 MB free.
- **Workaround:** run the renderer on Vulkan (§3.1.1 of
  `PLAYER_INTEGRATION.md`; BlackZoneDesktop has a Settings switch and
  `--vulkan`).
- **Next:** driver version of the affected machine, and whether Vulkan clears
  it there.

## Windows Vulkan path verified on one GPU

- **What:** the D3D11VA → Vulkan import (pool, imported fence as a timeline
  semaphore) was run on Intel UHD only.
- **Where:** `renderers/video/video_directx.rs` (`VulkanImportPool`).
- **Next:** NVIDIA and AMD — the D3D11_TEXTURE memory import and the
  D3D12_FENCE semaphore import are the parts drivers differ on; the log says
  `[vk_import] copy sync: GPU wait` or `CPU wait`.

## Windows GPU matrix untested

- **What:** decoder/renderer GPU pinning and the larger D3D11VA pool were
  verified on a single-GPU Intel machine only.
- **Impact:** possible `OpenSharedHandle failed` on dual-GPU laptops, or a
  decoder-open failure from memory on integrated GPUs (30 × 4K P010 surfaces
  ≈ 750 MB of shared RAM).
- **Where:** `decoders/ffmpeg_hw.rs` (`EXTRA_HW_FRAMES`,
  `set_render_adapter_luid`).
- **Next:** on an integrated + discrete laptop, check that the
  `[ffmpeg_hw] D3D11VA on adapter` name matches `[renderer] … adapter=`, with
  and without forcing the discrete GPU; run ABR switches with 4K HDR on an
  integrated GPU and on NVIDIA/AMD discrete. If memory fails, scale
  `EXTRA_HW_FRAMES` with resolution.

## Apple: kept VT session not checked visually

- **What:** decoder reuse on Apple (same-size rungs) and the new-session path
  were verified from logs; nobody watched for flicker or a wrong frame right
  after a switch.
- **Where:** `decoders/videotoolbox.rs`.
- **Next:** a visual check on macOS and an iPhone across several switches,
  including SDR ↔ 10-bit PQ.

## ASS subtitles: what differs from libass or is not verified

- **Heavy typesetting on weak TV SoCs.** Watched on Android (Galaxy S21,
  Google TV Streamer) and in Chrome (Windows laptop); Apple is built, not
  watched. A full-screen
  karaoke OP (580 events per frame) renders in ~10 ms on the S21 and
  30–60 ms on the Streamer's 4× Cortex-A55, which the render scale absorbs
  (signs at down to half resolution); a Cortex-A35 stick (Mi Stick 4K) will
  sit at half resolution and still drop animation frames there — the
  previous frame stays up meanwhile, video is not affected.
- **Legacy non-Unicode fonts.** Fonts with only a Big5 / Shift-JIS / legacy
  Arabic charmap (old fansub fonts) are not re-encoded for the way libass
  does; their text comes out as missing glyphs (libass-tests
  `font_nonunicode`).
- **`@Font` vertical alternates.** libass enables `vert`/`vkna` for `@Font`
  runs and so does the renderer, but the ffmpeg/libass build used for the
  golden references did not substitute the vertical form of `、` in MS Gothic
  where harfrust does. Not part of the golden set.
- **`YCbCr Matrix` is not applied.** Scripts tagged `TV.601` on BT.709 video
  are drawn with the colours as written (as ffmpeg's filter does; mpv
  corrects them).
- **ASS in ISO BMFF segments** (no standard carriage) and **MKV embedded
  tracks** are not read; MKV font attachments have to come through
  `Player::add_subtitle_font`.
- **Colliding events after a backward seek** are placed afresh; libass keeps
  the earlier placement for events it has already shown, so a stack can
  come out in a different order than before the seek.

Where: `player/src/renderers/subtitle/ass/`, golden data in
`player/tests/ass_golden/`.

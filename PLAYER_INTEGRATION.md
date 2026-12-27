# Player Integration Reference

> **Audience:** engineers embedding the `player` crate into a host
> application (TUI remote-control shells, Android/iOS apps, TV boxes).
> **Status:** describes the **implemented** API surface. The original
> request spec this file grew from has been fully delivered; sections
> below document behaviour as it exists in code today.
>
> Provider-agnostic rule still applies: the player exposes only generic
> primitives (interceptor, license resolver, event stream, sinks).
> All provider-specific behaviour (URL rewrites, auth headers, license
> body shapes) lives in downstream consumer crates.

---

## 1. Big picture

```
host app
  │  open_url / prepare / tracks / play / seek / events()
  ▼
Player<VideoSink, AudioSink>          one tokio runtime, host-provided
  │            │
  │            ├── download tasks (HttpClient + RequestInterceptor)
  │            ├── CENC ClearKey (set_clearkey / LicenseResolver)
  │            ├── per-platform HW decoder (HwVideoDecoder)
  │            └── A/V sync loops (wall clock + audio device clock)
  ▼
VideoRenderer / AudioRenderer         platform render + output paths
```

Key properties:

- **One `Player` per playback surface.** `Player` is `Clone` (cheap —
  shared `Arc` state); clones control the same playback.
- **The host owns windows/surfaces and the process model.** The player
  never creates windows.
- **Everything is event-driven**: subscribe via
  `player.events() -> broadcast::Receiver<PlayerEvent>` (64-deep ring,
  laggy subscribers get `Lagged` and continue from newest).

## 2. Lifecycle

```rust
let player = /* platform constructor, see §3 */;

player.set_request_interceptor(my_interceptor);   // optional
player.set_clearkey(kid_to_key_hex_map)?;          // and/or set_license_resolver
player.open_url(manifest_url).await?;              // MPD fetch + parse
player.prepare().await?;                           // init segments, codec probing
let tracks = player.get_tracks()?;
player.set_video_track(&adaptation, &representation);
player.set_audio_track(&adaptation, &representation);
player.set_subtitle_font(font_bytes)?;             // optional, enables subtitles
player.set_subtitle_track(&text_representation);   // optional
player.add_external_subtitle_track(&srt_bytes, opts)?; // optional, host-supplied .srt/.vtt
let handle = player.play()?;                       // spawns the pipeline
// ... events drive the UI; seek()/pause()/resume()/stop() any time
```

`play()` returns a `JoinHandle` that completes when playback truly ends
(EndOfStream, stop, or exhausted error retries). Internally, `seek()`
and track changes restart the pipeline without the handle completing.
After a natural end the pipeline is gone: `seek()` / `resume()` on the
`Player` do nothing until `play()` is called again (a parked
`set_start_position` is honoured, so "seek then play" replays from the
target). The `bridge` handle wraps this: its `play()` / `seek_ms()` after
`end_of_stream` replay automatically; "next episode" is the host's move
(shut the handle down, start a new one).

A `Player` may be reused for the next item (`stop()` → `open_url()` →
…). `open_url` starts a fresh session: position 0, no pending seek or
start position, no selected video / audio / subtitle track (they belong
to the previous manifest). So the next item plays from the start unless
the host resumes it — call `set_start_position` **after** `open_url`
(the bridge does it after `prepare()`); one set before is discarded.
Host settings survive: volume, interceptor, keys / licence resolver,
buffer config, subtitle font and style, ABR strategy.

### Resume semantics (important for retry UX)

When the video pipeline fails mid-stream (network death, decoder
fault), the player **retries internally from the current position**
(3 attempts with 1/2/3 s backoff; the budget refills after >10 s of
successful playback). The consumer sees `Buffering { Stall }` during
recovery. Only after exhausting the budget does it emit
`Error { kind: Decoder, .. }` and end playback — **parking the playback
position**. The next `play()` call resumes from that parked position
(priority: explicit `seek()` target > parked resume > start of
content). A consumer "Retry" button is therefore just `play()`.

## 3. Platform embedding

### 3.1 Desktop (Windows / Linux / macOS) — raw window handle

```rust
let player = Player::new_from_raw_handle(raw_window_handle, raw_display_handle, w, h);
player.resize(PhysicalSize::new(w, h));   // forward layout changes
```

The host keeps the window alive for the player's lifetime. Backends:
DX12 (Windows), Vulkan (Linux), Metal (macOS). HDR10 (P010) decodes via
D3D11VA / VAAPI / VideoToolbox and tonemaps in the player's wgpu shader
(see `player/HDR_TONEMAP.md`).

### 3.1.1 Desktop in-app — offscreen on the host's device (Slint, iced, egui)

A GUI toolkit that renders with wgpu can composite the video itself: the
player renders into an offscreen texture ring on the **host's** device and the
host samples the newest texture each frame (zero copy).

```rust
let player = Player::new_offscreen(device, queue, backend, w, h).await;
player.set_frame_ready_callback(|| { /* request a redraw */ });
// in the toolkit's render tick:
let texture: wgpu::Texture = player.current_video_texture();
```

- **One wgpu crate.** The player uses the Preclikos wgpu fork; the toolkit
  must resolve to the same crate, e.g. `[patch.crates-io] wgpu = { git =
  "https://github.com/Preclikos/wgpu.git" }`, or the texture types won't unify.
- **Device features** (intersect with what the adapter supports):
  `TEXTURE_FORMAT_NV12 | TEXTURE_FORMAT_P010 | TEXTURE_FORMAT_16BIT_NORM`
  (DX12 / Vulkan), `TEXTURE_FORMAT_16BIT_NORM` (Metal), plus
  `VULKAN_EXTERNAL_MEMORY_WIN32` on Windows + Vulkan.
- **Windows backend.** DX12 (default) or Vulkan; the D3D11VA decoder's frames
  are imported into either, zero copy. Picking the backend is the host's
  call (`wgpu::Backends::DX12` / `VULKAN`); a host that offers the choice
  should fall back to the other backend when the chosen one has no adapter.
- **Resize** the ring with the on-screen video size in physical pixels
  (`player.resize`), not a fixed size.
- Reference: `examples/desktop-slint` (the composition of a real in-app desktop host,
  with a UI-present gauge and `--backend vulkan|dx12`).

### 3.2 Android — embed model with TWO surfaces

The reference shell is `platform/android` + `examples/android` (`MainActivity.kt` + `lib.rs`).
A real host replicates this shape:

```
FrameLayout
 ├── videoView   : SurfaceView          ← MediaCodec renders here (direct mode)
 │     (wrapped in an aspect-ratio FrameLayout; see onVideoSize below)
 └── overlayView : SurfaceView (top)    ← wgpu/GLES — subtitles/UI, or video
       setZOrderMediaOverlay(true)         itself in the non-direct mode
       holder.setFormat(TRANSLUCENT)
```

```rust
// JNI side (both Surfaces acquired via ANativeWindow_fromSurface):
let player = Player::new_from_android_surface(overlay_window, w, h);
player.set_display_hdr_types(mask);             // Display.getHdrCapabilities bitmask
player.set_video_output_window(video_window);   // enables DIRECT mode
```

**Direct mode** (`set_video_output_window`) is the production path for
TV boxes: the decoder renders straight into the video `Surface`, frames
ride a hardware video plane, and **HDR10 / HDR10+ / Dolby Vision —
including dynamic metadata — reach the display exactly as the OS video
pipeline delivers them** (verified: a Google TV Streamer switches the
TV into HDR10+ mode; DV plays through the platform `video/dolby-vision`
decoder with RPUs intact). The overlay surface then only presents when
the active subtitle cue changes.

Without a video window the player renders video itself on the overlay
surface via GLES (OES external textures) with its own HDR→SDR tonemap —
the right mode for SDR displays and for hosts that can't provide a
second surface.

Host responsibilities in direct mode:

- **Aspect ratio + centering**: MediaCodec stretches to fill the surface.
  Listen to `PlayerEvent::Stats { current_resolution }` and resize the
  video SurfaceView to the content aspect — **and center it** (e.g.
  `Gravity.CENTER`; see `MainActivity.onVideoSize`). The overlay surface
  the player draws subtitles on is full-screen and has no way to know
  where you placed the video plane, so it anchors cues at the *full
  surface's* bottom-center. If the resized video plane is not centered
  (a `FrameLayout` defaults to top-left), letter-/pillar-boxed video and
  the subtitles drift apart and cues land off the picture / half into the
  black bar.
- **Display HDR caps**: pass `Display.getHdrCapabilities` types as a
  bitmask (bit 0 = Dolby Vision, 1 = HDR10, 2 = HLG, 3 = HDR10+).
- **Display timing** (since 0.1.60): the Kotlin `RustPlayer` reads the
  default display's vsync period, presentation deadline and app vsync
  offset itself (again on every refresh-rate switch) and samples the
  vsync phase from `Choreographer` about once a second. Direct mode then
  releases each frame the deadline plus one vsync ahead (at least 50 ms)
  and, when a frame lasts a whole number of vsyncs (24p on 24 Hz, 25p on
  50 Hz), stamps it in the middle between two hardware vsyncs. Without
  that, the audio clock's drift against the display parked the stamps on
  SurfaceFlinger's decision boundary for ~15 minutes every hour (frames
  dropped and repeated: micro-stutter). Nothing to do for the host; Rust
  hosts call `Player::set_display_timing` and `Player::on_display_vsync`.
  `reportDisplayTiming = false` / `alignToVsync = false` turn it off;
  `setDisplayTiming(...)` overrides the numbers (e.g. a non-default
  display).
- **Window lifetime**: both `ANativeWindow` refs must outlive the
  player; release them after dropping it.
- **Home → back with the player kept alive** (since 0.1.40): the system
  destroys both SurfaceViews in the background and creates new ones on
  return. Hand both planes over:
  - `surfaceDestroyed` → `setVideoSurface(null)` / `setOverlaySurface(null)`
    (Kotlin; Rust `set_video_output_window(null)` /
    `set_android_overlay_window(null)`). Each returns once the player no
    longer uses the old window.
  - `surfaceChanged` of the new surfaces → `setVideoSurface(surface)` /
    `setOverlaySurface(surface)`, then `setSize(w, h)`.

  The player pauses by itself when a plane goes away and resumes by itself
  once every plane is back, i.e. when the picture is on screen again — but
  only if the pause was its own: a user pause stays paused. **Do not pause
  or play from `onStop`/`onStart` as well**: a host pause before the
  surface goes away counts as a user pause and the player will not resume.
  The live MediaCodec is moved onto a private placeholder surface while
  the host has none and then onto the new window (no rebuild, no black);
  a codec that refuses the switch is rebuilt at the current position.
  Without these calls the player keeps drawing into the destroyed windows
  and the picture never returns.

The non-direct GLES path additionally supports **HDR passthrough**
(surface dataspace BT2020_PQ + SMPTE 2086/CTA-861.3 metadata) when the
display reports HDR10 — but HWCs on HDMI boxes typically refuse to
switch the HDMI output for GPU-composited layers (measured on MT8696),
so treat GL passthrough as phone-panel-only and prefer direct mode.

### 3.3 iOS / macOS — CAMetalLayer

```rust
let player = Player::new_from_metal_layer(layer_ptr, w, h);
```

Video decodes via `VTDecompressionSession`; HDR10 (PQ/HLG) requests a
10-bit (`x420`) destination and runs the same wgpu tonemap + scene
detection as desktop, falling back to VideoToolbox's internal 8-bit
conversion when the 10-bit destination is refused. Audio decodes via
FFmpeg (AudioToolbox's AAC decoder mishandles packetised access units).

**Direct mode** (the Android direct-mode analog): the host places an
`AVSampleBufferDisplayLayer` **under** the render layer and hands it over —

```rust
player.set_display_hdr_types(mask);       // bit 0 = DV, 1 = HDR10, 2 = HLG
player.set_video_output_layer(av_layer);  // before playback starts
```

(iOS FFI: `rustplayer_player_create_ex(metal_layer, video_layer, mask, …)`;
the Swift `RustPlayer` does all of it itself — `directMode` (default on) +
`hdrOutput` (default `.off` = the pre-0.1.56 picture pipeline; `.auto`
opts in to direct mode / EDR output on HDR screens); macOS hosts can use `player::macos_install_direct_video_layer`
and `player::macos_display_hdr_types`, as `examples/desktop` does.)

While the mask reports HDR10 or DV, compressed samples go straight into
the layer and the OS video pipeline decodes and presents them: **HDR10,
HLG and Dolby Vision — RPU dynamic metadata, profile 5 included — reach
the display as AVFoundation delivers them** (DV streams are handed over as
`dvh1` with their `dvcC`/`dvvC` when the display takes DV). The A/V sync
loop is unchanged; each frame it would show re-anchors the layer's
`controlTimebase` to its present time, so audio stays the master clock.
The render layer turns non-opaque and only carries subtitles. Seeks flush
the layer; ABR switches (also HDR↔SDR, DV↔HEVC) continue in place.
Rotation / resize only needs the host to keep the video layer's frame in
step with the render layer (the Swift wrapper does it in `setSize`).

**Home → back:** iOS fails the layer when the app goes to the background
(`-11847 Operation Interrupted`); the player falls back to its own
renderer and plays on after the audio-session interruption ends. The host
must call `set_video_output_layer` again on `willEnterForeground` — that
re-arms direct mode and rebuilds the live pipeline onto the layer at the
current position (the Swift wrapper and the iOS shell do this).

Fallback: on an SDR display (mask 0), without a layer, or when the layer
reports `failed`, the pipeline uses VideoToolbox + the player's renderer
(EDR output on HDR screens, otherwise the tonemap); a failed layer is
retired for the player's lifetime and the supervisor rebuilds at the
current position. Testing without HDR hardware: `RUST_PLAYER_DIRECT=1`
(or Swift `hdrOutput = .forced`, the iOS shell's `-RustPlayerHdrForced YES`)
uses direct mode on any display — the OS then tonemaps HDR / DV to SDR
itself; `RUST_PLAYER_DIRECT_FAIL_AFTER=N` simulates a layer failure after
N samples to exercise the failover.

### 3.4 Reference bridge core (`bridge`)

The bundled Android/iOS shells don't each re-implement the embed glue.
The platform-agnostic part lives once in **`bridge::bridge`** — a
thin, reusable layer over the player that a host binds to by:

1. constructing a `Player` for its surface (§3.2 / §3.3),
2. implementing the `BridgeHost` trait — `on_event(json)` plus the
   provider hooks `intercept` / `resolve_key`, and
3. calling `bridge::start(player, url, host) -> BridgeHandle`.

`BridgeHandle` is the **unified control surface** both shells expose
verbatim: `play` / `pause` / `seek_ms` / `set_volume` /
`position_ms` / `duration_ms` / `is_paused` / `tracks_json` /
`set_video_track` (+ `_soft` / `_auto`) / `set_audio_track` /
`set_subtitle_track` / `clear_subtitles` / `resize` / `shutdown`.

The core owns the open_url → prepare → tracks → `play()` orchestration,
a track-switch command channel, and the event pump that serializes every
`PlayerEvent` to one **unified JSON** schema (`{"type": …}`) — the same
events and the same `tracks_json` shape on both platforms. The Android
shell forwards that JSON to a Kotlin `PlayerBridge.onEvent(String)` and
wraps it in a `RustPlayer` listener; the iOS shell forwards it through a
C `event_cb`. Provider policy is delegated to the host the same way on
both: Android via a synchronous JNI upcall (`resolveKey([B)[B`), iOS via
an async oneshot token bridge (`rustplayer_intercept_complete` /
`rustplayer_resolve_key_complete`). This is deliberately the shape a future
generated **player → ready-made Kotlin/Swift binding** would wrap.

## 4. Network injection

Implemented exactly as originally specced — summary:

- `HttpClient` is the single HTTP entry point; the host injects an
  `Arc<dyn RequestInterceptor>` via `player.set_request_interceptor`.
  `intercept(url, RequestKind) -> PreparedRequest` may rewrite the URL,
  add headers, override method/body. `RequestKind` distinguishes
  `Manifest` / `InitSegment` / `Segment` / `License`.
- `LicenseResolver::resolve(kid: [u8;16]) -> [u8;16]` is consulted on
  cache miss; `set_clearkey(HashMap)` pre-populates the cache so the
  resolver is never called for known keys.
- `set_wrapped_licence(url, LicenceClient)` installs the built-in resolver
  for the wrapped-licence endpoint (`docs/CLEARKEY_WRAPPED_LICENCE.md`,
  protocol v2: ECDH P-256 + HKDF-SHA256 over ECDH ‖ the app version's client
  secret + AES-256-GCM, with an HMAC proof so the server can identify and
  revoke app versions). The POST goes through the interceptor as
  `RequestKind::License` (put the auth header there). Bridge:
  `StartConfig::wrapped_licence_url` / `_secret` / `_secret_id` or
  `BridgeHandle::set_wrapped_licence`; shells:
  `setWrappedLicence(url, clientSecret, secretId)`
  on Android/iOS, `options.wrappedLicence` on the web (where the key becomes
  a non-extractable WebCrypto key and all CENC decryption of that track runs
  through `crypto.subtle`).
- Both callbacks are time-boxed (~10 s, `set_callback_timeout`);
  failures surface as `Error { Interceptor | LicenseResolver }`.
- A link the interceptor cannot resolve (the host's link service is down or
  refuses): return `Err(Box::new(LinkUnavailable(reason)))`. Nothing is sent
  and nothing is retried by the HTTP client; a fatal stop reports
  `Error { LinkUnavailable }` with the reason. Shells: throw
  `LinkUnavailableException(reason)` from `onRequest` (Android), throw
  `RustLinkUnavailable(reason)` from `intercept` (iOS), return
  `{ unavailable: reason }` from `intercept` (web). Never send the player
  to a placeholder URL instead: the error would read as a network failure.
- Retry policy for transient HTTP/transport errors:
  `set_retry_policy(RetryPolicy)` — defaults 3 attempts, 250 ms initial,
  ×2 backoff, ±20 % jitter; retryable statuses 408/425/429/5xx.

## 5. Events

`player.events()` — `tokio::sync::broadcast::Receiver<PlayerEvent>`:

| Event | When | Payload highlights |
|---|---|---|
| `Idle` | construction | |
| `ManifestLoaded` | `open_url` ok | duration, track counts |
| `Prepared` | `prepare()` ok | |
| `Buffering { reason }` | initial / stall / seek / track switch | |
| `Playing` | first frame after any buffering | |
| `Paused` | `pause()` | |
| `Position` | ≤ 4 Hz | `position`, `duration`, `buffered_ahead_secs`, `bandwidth_bps` |
| `TrackChanged` | selection or ABR switch | `TrackKind`, `TrackInfo` |
| `GlitchRecovered` | the stream ended in the middle of the title and playback resumes there by itself; not fatal, report `detail` | detail |
| `SubtitleTrackFailed` | the selected subtitle track's file (or an essential font) did not load; not fatal, playback goes on without it | `representation_id`, `PlayerErrorKind`, detail |
| `Stats` | ≤ 1 Hz | see below |
| `EndOfStream` | natural end only (never on errors) | |
| `Error { kind, detail }` | fatal after internal retries | `PlayerErrorKind` |

`Stats` fields: `position_ms` (absolute position of the rendered frame, since 0.1.39; JSON `position_ms`), `video_frames_decoded`, `video_frames_dropped`,
`audio_underruns`, `net_stall_ms` (blocked-on-network ms in the last
second), `decoder_name` (e.g. `"MediaCodec"`, `"D3D11VA HEVC"`),
`current_resolution` (post-ABR, drives Android aspect),
`audio_peak_db: Option<[f32; 2]>` (VU meter),
`av_drift_ms: Option<i64>` — measured video-wall-clock minus
audio-device-clock drift since pipeline start. Expect a slow linear
trend from crystal mismatch (10–100 ppm); jumps indicate sync bugs.
The player logs a warning above |100 ms|.

`buffered_ahead_secs` = min(video, audio) decoded high-water PTS minus
current playback PTS — media that survives a network drop right now.

## 6. Tracks and metadata

`get_tracks() -> Tracks { video, audio, text }` — adaptations with
representations. Useful accessors:

```rust
// VideoRepresentation
r.label()                  // "1080p HEVC 10-bit · 8.5 Mbps · HDR10"
r.codec_short()            // "HEVC" / "H.264" / "AV1" / "Dolby Vision"
r.is_hdr10() / r.is_dolby_vision() / r.is_10bit()
r.dv_profile()             // Some(8) for dvh1.08.06
r.dv_base_layer_playable() // false for profile 5 (needs a platform DV decoder)
```

Colorimetry note: the player does **not** trust MPD colour signalling
(real streams mis-declare BT.709 on PQ content). The decode pipeline
parses the SPS VUI from the init segment — `transfer_characteristics`
16 (PQ) / 18 (HLG), BT.2020 primaries, bit depth — and that drives the
HDR path selection per representation, including mid-stream ABR
SDR↔HDR swaps. The manifest flags above are for UI/ABR filtering only.

Dolby Vision representations commonly live in their **own adaptation
set** — enumerate all of `tracks.video`, not just the first.

## 7. ABR

```rust
player.set_abr_strategy(AbrStrategy::BandwidthEwma { safety_factor: 1.43 }); // bridge default
player.set_abr_video_profile(AbrVideoProfile::HdrPreferred); // or SdrOnly / LockedDepth(8|10) / Adaptive
```

Selection follows hls.js: a rung is taken UP when `bitrate × safety_factor
≤ estimate` (1.43 = 1/0.7, hls.js `abrBandWidthUpFactor` / ExoPlayer
`bandwidthFraction`), and the playing rung is KEPT while it still fits
`0.95 × estimate` (`abr::ABR_STAY_FACTOR`, hls.js `abrBandWidthFactor`) —
the hysteresis that stops an estimate hovering at a rung boundary from
flapping every switch interval (8 s, Shaka `abr.switchInterval`).

What keeps a fluctuating connection from switching back and forth
(`abr::decide`, measured in the `abr::tests::sim_*` network simulation):

- **Estimate:** Shaka's two time-weighted averages (2 s and 5 s half-life),
  the lower one counts, fed by video segments only. A drop shows within a
  segment or two; a rise must last to lift the slow average too.
- **The buffer rides out a dip.** A down-switch waits while the buffer would
  last 30 s at the current estimate (a full 30 s buffer carries a dip to 70 %
  of the rung down to ~9 s). Below a quarter of the buffer target (4-8 s) it
  goes at once, switch interval or not.
- **Up-switches** wait for 4 s of buffer, and after an up-switch that was
  reversed within a minute, the next one waits 15 s after the down-switch,
  doubling per reversal up to 2 min; an up-switch that holds a minute resets it.
- **A switch keeps the buffer.** NEW takes over where the downloaded media
  ends: everything already downloaded plays, OLD stops downloading, and NEW
  downloads behind it within the same buffer budget. The new quality shows
  once the buffer has played out (up to `BufferConfig::max_secs`). An
  up-switch on a link that carries the new rung with the usual margin keeps
  only 20 s of the buffer when at least two segments more are downloaded:
  the rest is fetched again at the better rung, which then shows ~20 s
  sooner. A dip that lands while a segment is downloading counts once the
  buffer is low: the rate that download achieves so far (not only finished
  downloads) feeds the decision, and a down-switch abandons the slow
  download to fetch that segment at the lower rung. Leaving a
  rung the decoder cannot keep up with, or one the profile no longer allows,
  still splices at the next segment boundary, and so does
  `change_video_track_soft` (test hook).

Manual `change_video_track()` wins over ABR (resets strategy to
`Manual`). DV representations whose base layer can't play (profile 5
without a platform DV decoder) are never auto-selected.

## 8. HDR / Dolby Vision

Per-platform behaviour (details in `player/HDR_TONEMAP.md`):

| Platform | HDR10 | HDR10+ dynamic | Dolby Vision | Output |
|---|---|---|---|---|
| Windows / Linux | ✅ tonemap (wgpu mobius + scene detection) | metadata parsed, detection preferred | profile 7/8 base layer | SDR |
| macOS / iOS | ✅ tonemap (same shader, 10-bit VT dest), or EDR output on HDR screens | as above | profile 7/8 base layer | SDR / EDR |
| **macOS / iOS, direct mode** | ✅ **native** | in-bitstream metadata passed to the OS | ✅ **native (`dvh1` into AVSampleBufferDisplayLayer, RPUs intact; profile 5 included)** | display-negotiated |
| Android, GL path | ✅ tonemap (GLES port + GL scene detection) or GL passthrough on capable panels | SEI parsed → tonemap peak | profile 7/8 base layer | SDR / panel HDR |
| **Android, direct mode** | ✅ **native** | ✅ **native (ST 2094-40 reaches the display)** | ✅ **native (platform `video/dolby-vision` decoder, RPUs intact; profile 5 included)** | display-negotiated |

Host controls:

- `capabilities()` / `probe_capabilities()` — what this build can play.
- `set_display_hdr_types(mask)` — display capability hint (Android, macOS, iOS).
- `set_video_output_layer(ptr)` — enable direct mode (macOS / iOS; an
  `AVSampleBufferDisplayLayer*` under the render layer, see §3.3).
- `set_video_output_window(ptr)` — enable direct mode (Android); null on
  `surfaceDestroyed`, the new window on return (see §3.2).
- `set_android_overlay_window(ptr)` — re-target the overlay surface
  (Android, since 0.1.40; null = detach).
- `set_hdr_tonemap(HdrTonemapParams)` — tonemap tuning where
  `hdr_tonemap_tunable` is true; default reproduces the SDR ladder's
  reference transcode. Irrelevant in direct mode (display tonemaps).

## 9. Subtitles

```rust
player.set_subtitle_font(ttf_bytes)?;            // required before cues render
player.set_subtitle_track(&text_representation); // WebVTT (single file or segmented)
player.clear_subtitle_track();
```

Rendering is built in on every platform: wgpu overlay pass on
desktop/Apple, GLES quad on Android (including direct mode, where the
translucent overlay surface presents only when the active cue changes).
Text styling is white + drop shadow by default (`set_subtitle_style` for
colours/size). ASS/SSA tracks are drawn by their own renderer into the
same RGBA bitmaps (see "ASS / SSA" below).

**Placement — the model.** Cues are positioned by their WebVTT settings —
`line:` (percentage or line number, with `,start|center|end`), `position:`
(with `,line-left|center|line-right`), `align:` and `size:` — through a
port of media3's `SubtitlePainter.setupTextLayout`. Everything is derived
from two rectangles the renderer computes itself:

| Quantity | Value | media3 equivalent |
|---|---|---|
| Layout box | `anchor = Screen` (default): the whole surface. `anchor = Picture`: the aspect-fitted picture. Either way the host's bottom inset raises the box's bottom edge. | `SubtitleView` bounds minus padding |
| Type height | the aspect-fitted **picture** height minus the bottom inset, under both anchors | `viewHeightMinusPadding` of a `SubtitleView` inside `AspectRatioFrameLayout` |
| Text size | 5.33 % × type height (× `SubtitleStyle::size_scale`) | `DEFAULT_TEXT_SIZE_FRACTION` |
| Bottom padding (cue without `line:`) | 8 % × type height above the box's bottom edge | `DEFAULT_BOTTOM_PADDING_FRACTION` |
| Line box | font ascent + descent (+ line gap), baseline at the ascent | `StaticLayout` |
| Horizontal padding | 0.125 × text size each side | `INNER_PADDING_RATIO` |

A letterbox that is **baked into the frame** (a 2.39:1 film delivered as
1920×1080 with black bars) is not a letterbox to the renderer: the picture
is the whole frame, type height = surface height, and the cue lands in the
black bar 8 % of the surface height above the bottom edge. Only a real
aspect mismatch between content and surface produces a picture rectangle
smaller than the surface.

**What the host must (not) do.** `set_subtitle_safe_insets(bottom_px)` is
the one host input that moves cues; it is logged at Info as `[subs] bottom
safe inset Npx`. Pass the real `WindowInsets` bottom (system bars, cutout)
and nothing else — no TV title-safe percentage. An ExoPlayer app that pads
its `SubtitleView` should pass exactly that padding; one that does not
should pass 0. Wrong values here were the cause of "our subtitles sit
higher than ExoPlayer's" reports more than once.

**Matching a specific ExoPlayer app.** ExoPlayer has two common layouts and
the anchor selects between them: `PlayerView` mounts `SubtitleView` inside
the `AspectRatioFrameLayout` → `anchor = Picture`; an app with a
full-screen `SubtitleView` (measured 2026-09-26 on a
Google TV Streamer) → `anchor = Screen`, the default. With the right anchor
and inset the residual against ExoPlayer is ~1 % of the surface height.
To verify, park a cue on screen (pause), `adb exec-out screencap -p`, and
compare the glyph bottom row between the two apps on the same title —
the numbers, not the impression.

Inline tags, `region:` and `vertical:` are still ignored (vertical text
renders horizontally).

**Fonts.** The overlay embeds two faces: Roboto Regular as the primary —
what ExoPlayer's `SubtitleView` draws with, so cues look the same as in a
media3 app on every platform — and DejaVu Sans as a per-glyph fallback
(music note, dashes, symbols Roboto lacks), the way Android's text stack
falls back to NotoSansSymbols. `set_subtitle_font(bytes)` /
`RUST_PLAYER_FONT` replaces the primary face only: a glyph the host's font
lacks still comes from DejaVu instead of a tofu box.

Cue rasterization runs on the overlay's own worker thread, which keeps the
cue under the playhead and the one after it baked ahead of time. The render
path only looks a finished bitmap up, so a cue appearing never costs a
frame. After a seek the worker may be a frame or two behind, during which
no cue is drawn.

### External (sidecar) subtitle tracks

Desktop hosts own the file picker; the player takes the bytes and turns
them into an ordinary selectable track:

```rust
let track = player.add_external_subtitle_track(
    &std::fs::read("movie.cs.srt")?,
    ExternalSubtitleOptions {
        language: Some("cs".into()),
        label: Some("movie.cs.srt".into()),
        ..Default::default()      // format + encoding auto-detected
    },
)?;
player.set_subtitle_track(&track);        // same call as a manifest track
```

- Appears in `get_tracks().text` after the manifest's own text
  adaptations; `TextRepresentation::is_external()` tells them apart, and
  `label()` reports a cue count instead of a bitrate.
- SubRip (`.srt`) and WebVTT (`.vtt`) are both accepted, detected from the
  payload rather than the file name.
- Character encoding is detected too (`chardetng`): UTF-8 when the bytes
  are valid UTF-8, otherwise a legacy guess — CP1250 / ISO-8859-2 `.srt`
  files are the norm for Czech and Polish subs. Override with
  `options.encoding` (any `encoding_rs` label) when a short file is
  guessed wrong.
- `options.time_offset_ms` shifts every cue, for a file cut against a
  different release. `options.forced` marks the track as forced
  subtitles.
- Errors are a [`SidecarError`]: empty file, not-a-subtitle-file, no
  parseable cues, or an unknown forced encoding — distinct enough for a
  host to show a useful message.
- Can be added before `prepare()`; they show up in `get_tracks()` once
  the manifest is prepared. Dropped by `open_url` (subtitles for the
  previous stream are meaningless against a new one), by
  `remove_external_subtitle_track(id)`, or by
  `clear_external_subtitle_tracks()`.
- `.ass` / `.ssa` files are accepted the same way (`SubtitleFormat::Ass`,
  detected from the `[Script Info]` header) and render styled — see below.

### ASS / SSA (styled subtitles)

ASS tracks render with their full styling: fonts, colours, borders,
shadows, `\pos` / `\move` / `\org`, rotation in 3D, shear, `\clip` /
`\iclip` (rectangles and drawings), `\p` vector drawings, `\blur` / `\be`,
`\fad` / `\t` animation, karaoke (`\k`, `\kf`, `\ko`), collision stacking,
`WrapStyle` 0–3, right-to-left text and `@Font` vertical text. The renderer
(`renderers/subtitle/ass`) is a port of libass in pure Rust — HarfBuzz's
shaper (harfrust), skrifa outlines, zeno rasterization — so it builds for
every target, wasm included. Golden tests compare it against libass frame
by frame (`player/tests/ass_golden`, regenerated by `scripts/ass_golden.sh`).

ASS events are laid out on the **aspect-fitted picture** (the script's
PlayRes mapped onto the video), not on the cue layout box: the anchor and
the bottom inset don't move them, `SubtitleStyle::size_scale` scales
dialogue but not explicitly positioned typesetting (libass font scale), the
colours come from the script. Animated events re-render for every video
frame on the overlay's worker, which prefetches the frame its render time
says it can still make; static frames are rendered once per change, like
cues. Until a frame is ready the previous one stays up. Busy frames (a
typeset sign is often hundreds of one-glyph events) render on up to three
more threads; all ASS threads run at low priority (Android), so playback
keeps its cores. Frames render at most 1920×1080 (a 4K picture gets a
1080p frame drawn larger), and while animation frames take more than two
video frames to render, their resolution drops step by step to half and
climbs back when there is time — on a weak TV stick signs get softer, not
slower. Lines that stay up are always rendered at full resolution. The
GPU does the final blend: a frame reaches the overlay as 8-bit coverage
masks in one atlas plus a triangle list, not as an RGBA picture. In the
browser the frames render in a Web Worker (same renderer, see
`platform/web/README.md`), so the page's thread only draws them.
`[subs/ass] perf` (info, every 5 s while ASS is on screen) reports render
times, frame size, the render scale, how many draws had their own frame
(`exact`), a held one or none, and the composite cache hit rate.

**From a manifest.** A text AdaptationSet with `codecs="ass"` (or
`mimeType="text/x-ssa"`) and one file in `BaseURL`:

```xml
<AdaptationSet contentType="text" mimeType="text/x-ssa" codecs="ass" lang="cs">
  <SupplementalProperty schemeIdUri="urn:dvb:dash:fontdownload:2014" value="1"
      dvb:url="fonts/OpenSans-SemiBold.ttf" dvb:fontFamily="Open Sans Semibold"
      dvb:mimeType="application/font-sfnt"/>
  <SupplementalProperty schemeIdUri="urn:dvb:dash:fontdownload:2014" value="1"
      dvb:url="fonts/Roboto-Medium.ttf" dvb:fontFamily="Roboto Medium"/>
  <Representation id="sub-cs" bandwidth="1000"><BaseURL>subs/cs.ass</BaseURL></Representation>
</AdaptationSet>
```

A complete, commented manifest: `docs/examples/ass-reference.mpd`.

The fonts (DVB-DASH font download, ETSI TS 103 285 §7.2 — any number per
track, URLs relative to the MPD's base) are fetched when the track is
selected, before its first frame. Selecting the track holds playback
(`Buffering { TrackSwitch }`) until the script and its fonts are in; the
HTTP client's timeouts and `RetryPolicy` bound the wait. `EssentialProperty`
instead of `SupplementalProperty` marks a font as required: when it, or the
script, does not download (or the script does not parse), playback goes on
without the track and the host gets `SubtitleTrackFailed { representation_id,
kind, detail }` (`subtitle_track_failed` in the bridge JSON; selecting the
track again retries). A supplemental font that fails only falls back like
any unknown font. The script's charset is detected like a sidecar's. ASS
inside ISO BMFF segments has no standard carriage and is not read.

**Font cache.** The fonts of a track download in parallel (four at a
time). With a cache directory set, a font is read from disk when it is
there and written there after a download, so the next episode that names
the same font does not download it again: `Player::set_font_cache_dir(Some
(dir))`, Android `RustPlayer.fontCacheDir = File(context.cacheDir,
"subtitle-fonts")`, iOS `RustPlayer.fontCacheDirectory` (a folder under
`Caches`); set it before `start`. Off by default; ignored on the web (the
browser HTTP cache covers it). Files are `<sha256>.font`, keyed by the font
URL without its query string and fragment (tokenised URLs still hit). The
player only adds files and refreshes a file's modification time when it
uses it; bounding the size is the host's job: delete the oldest files by
modification time, or the whole folder, at any time. A missing or damaged
file is simply downloaded again. Nothing stays in memory past the track.

**Fonts.** Scripts name fonts by family; a face matches the libass way
(family name, then the closest weight/slant, or full / PostScript name).
Faces come from, in order: the script's `[Fonts]` section, fonts the host
added with `Player::add_subtitle_font(bytes)` (TTF/OTF/TTC; a fonts folder,
MKV attachments — returns the faces added, duplicates are ignored, kept
across tracks), manifest font downloads, then the built-in Roboto and
DejaVu Sans as the fallback for any family not found. Commercial fonts that
fansubs name (`Trebuchet MS`, `Times New Roman`) are not built in: list
them in the manifest or add them on the host, or the text sets in Roboto.

Desktop test shell: drop a `.ass` (or a font file) on the window,
`subfile <path>` / `subfonts <dir>` on the console, or
`RUST_PLAYER_SUB_FONTS=<dir>` (Android test app: `sub_fonts_dir.txt`).

## 10. Error semantics

| Situation | Behaviour | Surfaced as |
|---|---|---|
| Manifest or segment index (sidx) download fails in `open_url` / `prepare` | error from the call | what failed it: `Network`, `Http { status }`, `Interceptor`, `LinkUnavailable` |
| MPD unreadable, no playable representation | error from `open_url` / `prepare` | `ManifestParse` |
| Segment transient (408/425/429/5xx, transport) | retried per `RetryPolicy` | `GlitchRecovered` on success |
| Segment 401/403/404 | not retried | `Http { status }` |
| Interceptor / resolver `Err` or timeout | not retried | `Interceptor` / `LicenseResolver` |
| Interceptor returns `LinkUnavailable` | not sent, not retried by the HTTP client | `LinkUnavailable` |
| Multi-period MPD | rejected in `open_url` | `ManifestParse` |
| Video pipeline death mid-play | internal retry from current position (3×, backoff, budget refills with progress) | `Buffering { Stall }` while retrying; when exhausted, an `Error` + parked resume position: of the kind that failed the last download (`Network`, `Http`, `LinkUnavailable`, …) when downloads gave up, `Decoder` otherwise |
| DV profile 5 without platform DV decoder | rejected at pipeline start | `Decoder` (Android: clear message) |
| GPU without OpenGL ES 3.0 (Android: Mali-450 on older Amlogic boxes, e.g. Mi Box 4) | with a video Surface: plays without a GPU (direct-mode video, CPU-composited subtitles); without one: no player is created, `isStarted == false` | nothing / `UnsupportedGpu` (`onError("gpu_unsupported", …)`), permanent for the device, do not retry |
| Natural end | — | `EndOfStream` (guaranteed NOT emitted for error stops) |

Known gap (tracked): the **audio** pipeline has no internal retry yet —
an audio-side death parks playback in `Buffering { Stall }`.

### Native crashes (Android, Crashlytics)

Since 0.1.38 the AAR's `librustplayer.so` is stripped (JNI exports only, no
symbol table, no debug info) but carries a GNU build-id. The player's publish
workflow uploads the matching unstripped library straight to Crashlytics for
the apps in its `CRASHLYTICS_APP_IDS` variable; the symbols are not published
anywhere else (see `docs/RELEASING.md`). The host app only needs
`com.google.firebase:firebase-crashlytics-ndk` on its classpath: no
`nativeSymbolUploadEnabled`, no symbol download. A new consuming app gets
symbolicated native frames once its Firebase app ID is added to that variable.

## 11. Backward compatibility

The original guarantees hold: `NoopInterceptor` default,
`set_clearkey` pre-populates the key cache, `events()` always valid,
and the bundled test shells (`examples/`) play
`https://preclikos.cz/examples/encrypted/manifest.mpd` end-to-end with
hardcoded keys. Additions since the original spec are strictly
additive; the only signature-level changes were new optional fields on
`PlayerEvent::Stats` (consumers matching with `..` are unaffected).

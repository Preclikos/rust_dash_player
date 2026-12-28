# Changelog

One version line for all platforms (see `docs/RELEASING.md`). Desktop hosts
pin `desktop-vX.Y.Z`; Android, iOS and web consume the published packages.

## Unreleased

### All platforms

- **A seek no longer kills the pipeline it asked for.** The seek (and the
  audio watchdog) sent its stop signal after flushing the audio output. With
  passthrough that call can take longer than the teardown, and the signal then
  ended the new pipeline instead: the picture stopped with a full buffer and
  no error. The signal now goes out before the next pipeline can start.
- **A failed quality switch is taken back.** The new quality stayed recorded
  as selected although the old one kept playing, so ABR never asked for it
  again; on a slowing line that ended in stalls.
- **The request hook is asked a second time after a timeout.** One slow answer
  (10 s) used to fail the whole start.
- **A manifest without picture size plays.** The size comes from the stream
  (SPS) instead of 0x0.
- **A failure during a quality switch is retried.** A pipeline that failed
  while the next quality was being fetched ended playback at once; it now gets
  the same three retries as at any other moment.
- **An outage at a start or seek is waited out.** The init segments gave up
  after a few seconds although media segments wait for `network_outage_secs`.
- **Broken audio is restarted and reported.** A failed audio pipeline was only
  logged and the title went on silent. It is now rebuilt in place (up to three
  times around one spot) and reported through `GlitchRecovered`. Audio that
  never worked, such as an unsupported codec, still leaves the picture playing,
  but is reported as well.
- **The picture no longer waits for audio that has ended**, and the audio
  watchdog cannot restart a player that was just stopped.
- **wgpu fork 30.0.2** (was 30.0.1; our patches are unchanged). Fixes a
  use-after-free when a device is lost and a texture leak on a failed surface
  acquire. On macOS and iOS SDR surfaces are now tagged sRGB: colours on
  wide-gamut displays are less saturated than before, as they should be.
  Hosts that share the device (`desktop-vX.Y.Z`) must patch wgpu to the same
  tag, `v30.0.2-fork`.

### Web TVs (Tizen, webOS)

- **Renamed from `tizen` to `webtv`**, as webOS runs the same build. The
  directory is `platform/webtv`, the files `rustplayer-webtv.js` and
  `pkg/rustplayer_webtv*`, the global `RustPlayerWebTv` and its class
  `WebTvPlayer`. Hosts have to follow when they move to this version.

### Android

- **A held picture is not a stuck decoder.** While the picture is paused or
  waits for audio, a codec with few output buffers takes no input. After 3 s
  that was treated as a fault and the decoder was restarted, three times in a
  row, then playback failed.
- **Setting the same video window again does nothing.** Some codecs refuse a
  switch to the surface they already have, which cost a pipeline rebuild.

## 0.3.21

### All platforms

- **A stream that ends in the middle of the title resumes by itself.** When
  the pipeline ran out well before the end without any error, playback stopped
  with a `network` error although the buffer was full. The player now rebuilds
  the pipeline at the same position and raises `GlitchRecovered` with the
  reason (Android: `onGlitchRecovered`). Only a stream that ends at the same
  place a fourth time is reported as an error.

### Android

- **A full 4K decoder no longer locks itself up.** While the codec refused
  input, the frames it had finished were not collected, so a small output pool
  could fill up for good (`input-buffer stall 3000ms`). They are now collected
  while waiting. The error is raised only when the codec gives no output
  either, and says how many output buffers were out.

## 0.3.20

### All platforms

- **Each failed start is reported once.** A manifest or index download that
  fails at start reached the host twice: as the player's `Error` event with
  its real kind (`manifest_parse`, `network`, `http_401`, …) and again from
  the bridge as `other` (`open_url: …` / `prepare: …`). The bridge no longer
  repeats it, and every `open_url` / `prepare` failure now raises the
  player's `Error` event.
- **"Stream ended prematurely" errors say why.** The error detail now ends
  with a short trace of how the pipeline stopped: which of download, decode,
  video supervisor or sync loop ended first, its reason and the segment it
  had reached, plus the switches and events just before.

### Tizen (MSE)

- **High-bitrate CENC titles play clean on Samsung Tizen 5.0.** The TV's
  ClearKey CDM could not keep up with ~25 Mbit/s 4K HEVC (blocking, smeared
  motion, jumps, A/V sync loss); hosts can let the player decrypt instead
  (`decryptInEngine: true`), which appends clear fMP4 and needs no EME.
- **Back-buffer eviction removes whole segments only**, at a segment
  boundary and at least 12 s behind the playhead, never mid-GOP.
- **No early "playing" after a seek outside the buffer**: the spinner clears
  when the picture moves at the new position.

## 0.3.19

### All platforms

- **Starting paused works.** A host that starts paused (`startPaused`, e.g.
  a watch party) now gets the first frame and `ready` and then waits for
  `play()` / `resumeAfter()`; opening the manifest no longer clears the
  paused state, so playback no longer started on its own.

### Android example

- **On-device test suite.** "Player tests" in the demo app runs the player
  scenarios on a device with a checkbox list and a JSON report; it can be
  started from adb (`--es run all`).

## 0.3.18

### Android

- **2160p on MediaTek TVs.** The decoder is told the content frame rate
  (MPD `@frameRate`). Without it a MediaTek TV decoder reserved for 60 fps and
  refused 2160p for lack of resources, so 2160p titles failed to start on sets
  that decode them fine at 24 fps.
- **Decoder headroom fallback.** When a decoder configured with headroom for
  the largest rung of the ladder fails to configure or start, the next build
  asks for the picture's own size; a switch to a larger rung then builds a new
  decoder.
- **No ANR on returning to the app.** The placeholder surface used while the
  app is in the background is deleted off the main thread; deleting it in
  `surfaceCreated` could block long enough for an ANR.

### iOS

- **Crash reports show player source lines.** The XCFramework carries line
  tables, so the app's dSYM gives player frames file and line; the shipped
  app binary is stripped by Xcode as before.

### All platforms

- **Refusals say why.** A refused licence or manifest request carries the
  first 300 characters of the server's response in the error
  (`http 401: {...}`); licence errors also state the size and type of the
  request that was sent.

### Tizen (new)

- **MSE + EME player for Samsung Tizen TVs** (`platform/tizen`, Chromium
  56-63): the engine keeps manifest, link resolution, licence, ABR, buffering
  and subtitles and appends the original fMP4 to MSE; the TV decrypts through
  EME ClearKey, decodes and keeps A/V in sync. ASS rendering runs in a Worker.
  Includes an on-device test app and a toolchain self-test. Not published as a
  package yet.

## 0.3.17

### Windows

- **Audio passthrough.** `set_audio_passthrough(true)` now works on Windows
  too: E-AC-3 (Dolby Atmos included) and AC-3 go untouched to an HDMI receiver
  over WASAPI in exclusive mode. While such a track plays, other applications
  are silent on that device and the volume is the receiver's. A device that
  does not take the format gets decoded PCM as before. Default off.

### Android, Windows

- **Passthrough audio that starts after the video is in sync.** The output
  counts from its first access unit, so a track starting 0.5 s after the
  picture played 0.5 s early until the next seek. The gap is now filled with
  silent access units, at the start and where the stream lost one. Starts and
  seeks begin at the access unit nearest to the target (within 16 ms, before
  up to 32 ms or, at a segment boundary, up to a segment).
- **No hang when stopping a paused passthrough.** Writing to the full buffer of
  a paused output never returned, and the teardown waited for it (tracks above
  ~700 kb/s paused before the sound started).

## 0.3.16

### All platforms

- **Edit lists are applied.** A track's edit list (the single `elst` edit
  packagers such as Shaka Packager write into the init segment) is now
  subtracted from its sample times. Packaged B-frame video no longer shows
  late by its reorder delay (83 ms for 24 fps HEVC with two B-frames) and
  encoder priming at the start of AAC / E-AC-3 tracks is skipped, so audio
  and picture line up — previously audio led the picture by 70–80 ms on such
  content.

## 0.3.15

### All platforms

- **Errors say what failed.** `manifest_parse` now means the MPD itself:
  a manifest or segment-index download that fails in `open_url` /
  `prepare` reports what failed it (`network`, `http_<status>`,
  `interceptor`, `link_unavailable`). A pipeline that gives up mid-play
  because downloads failed reports that kind instead of `decoder`.
- **New error kind `link_unavailable`.** An interceptor that cannot resolve
  a link returns `LinkUnavailable(reason)`: nothing is sent, nothing is
  retried by the HTTP client, and a fatal stop carries the host's reason.
  Android: throw `LinkUnavailableException` from `onRequest`; iOS: throw
  `RustLinkUnavailable` from `intercept`; web: return
  `{ unavailable: reason }` from `intercept`.
- **Android: an exception from `onRequest` no longer sends the original
  URL.** The request fails as `interceptor`; before, the unrewritten URL
  went out (to the app's own API, with whatever it carried).
- Request errors are typed (`RequestError` with its `PlayerErrorKind`)
  instead of being read back from the message text.

## 0.3.14

### All platforms

- **FFmpeg 8.1.4** (was 7.1.1) on Windows, Linux, macOS and iOS (audio).
  `player/scripts/build-ffmpeg.sh` is the one place that decides the version
  and configuration: CI, the iOS xcframework and desktop hosts all run it.
  Builds go into a cache by version with a completion stamp (an interrupted
  build is redone, a finished one reused; versions side by side), the
  source is checked against its SHA-256, and `--print-env` gives the build
  environment for a workflow. Windows uses `player/scripts/ffmpeg-windows.ps1`,
  a pinned prebuilt of the same version with the same layout. Hosts building
  with the player's FFmpeg on Linux/macOS: take the environment from
  `--print-env` (the vendored `-L` must come first on the link line).

## 0.3.13

### All platforms

- **ABR on a fluctuating connection: fewer switches, far fewer stalls.** An
  automatic switch no longer throws the downloaded buffer away: the new
  quality takes over where the buffer ends, so up to 30 s of video is not
  downloaded twice and a down-switch no longer leaves one segment between
  the picture and a stall. A dip the buffer can carry no longer switches
  down; an almost empty buffer switches down at once. Up-switches that get
  reversed back off (15 s, doubling to 2 min). The estimate is Shaka's
  fast/slow time-weighted pair over video segments only (audio segments
  measured the round trip and pulled it down). In a network simulation
  (`abr::tests::sim_*`, 20 runs each) a Wi-Fi alternating 22/7 Mb/s every
  30 s went from 602 switches and 110 s of stalls to 51 and 16 s, a random
  2-20 Mb/s link from 124 s of stalls to 24 s; a steady link is unchanged.
  When the link is back after a dip and carries the better quality with the
  usual margin, the switch keeps 20 s of the buffer and fetches the rest
  again at the new quality, so it shows ~20 s sooner, at no extra stall.
  A link that collapses while a segment downloads is seen at once: with the
  buffer low, the rate of the download in flight counts (segment downloads
  report progress), and the down-switch abandons that download. On a
  Google TV Streamer at 6 → 1.2 Mb/s this was a stall with the rung
  unchanged; now a seamless down-switch. The frames decoded just before a
  switch that keeps the hardware decoder now reach the screen instead of
  being dropped, which showed as a ~0.2 s buffering at such switches.
- Conformance harness: `--abr <safety_factor>` runs the ABR engine, and
  `scripts/conformance/rangesrv.py --shape HI:LO:PERIOD` throttles the test
  server like a link alternating between two rates.

## 0.3.12

### All native platforms

- **Manifest and licence calls step around a dead API machine.** When DNS
  names several addresses for the host, the calls spread over them (two at
  random, the one with fewer calls in flight wins) and a machine that stops
  answering is left out for 30 s, doubling up to 5 min; a TCP check and one
  trial call bring it back. A failed connect moves on at once, and a GET
  also moves on after a 502/504/503 or a broken body. The rules match what the
  clients of a real deployment apply to their own calls, process-wide (`net_balance.rs`).
- **No change for segments or one-address hosts.** Init and media segments
  never take this path, and a host with one address goes out on the shared
  client as before. The only extra work is a DNS check every 60 s per host.
  The browser build is unchanged: `fetch` picks the address there.

## 0.3.11

### Android

- **A new decoder starts on Realtek TVs again.** An OMX vendor pipeline
  (Realtek DVO, TCL Google TVs) keeps the video window's layer bound to the
  decoder whose last frame it still shows, and a new decoder on that window
  never starts (`VideoClient: failed to run decoder`, every
  `dequeueOutputBuffer` -10000) — at an ABR switch between SDR, HDR10 and
  Dolby Vision, at a manual quality change, after Home. Before an OMX
  decoder is configured on a window a previous one rendered into, one black
  GL frame replaces that frame (`window_clear`); the switch shows ~0.5 s of
  black there. Codec2 decoders take a used window fine and skip it.
  Reproduced and verified on a TCL RTD2875P (ABR, Dolby Vision, manual
  switches, Home, 20-switch stress); no change on a Galaxy S21, a
  Chromecast with Google TV and a Google TV Streamer.
- **The 0.3.10 park now works on OMX decoders.** The placeholder surface
  held 4 images, and ACodec refused it ("new surface holds onto more
  buffers (5) than planned for (4)"); it holds one now.
- **Realtek no longer waits 4 s before every new decoder.** The 0.3.8
  "slow release" was a misdiagnosis of the above (a codec's delete takes
  3-12 ms there); the wait is still learned on a device whose fresh codec
  fails its first frame.
- Decoder errors say whether the window was cleared
  (`window cleared Nms` / `window clear failed: …`).

## 0.3.10

### Android

- **A direct codec is moved off the screen before it is stopped.** Its
  output goes to the private placeholder surface (the one Home already
  uses), which hands every buffer back at once, and only then
  `AMediaCodec_stop` runs. Stopped while some of its frames still sat on
  the display, an OMX codec waited for those buffers; on Realtek the vendor
  service then let the decoder core go only when its watchdog forced it,
  about 3 s later, and the next codec failed its first frame (Jellyfin
  Android TV #5908). ExoPlayer drains a codec before releasing it for the
  same reason. Same on every device; on fast-release Codec2 decoders it
  costs ~45 ms at an ABR switch the old codec cannot take in place.
  Measured on a Galaxy S21 (A/B, 19 releases each, no errors).
- Decoder errors now say how the previous codec went away
  (`previous codec parked, stop Nms, delete Nms`), so field reports show
  whether the release was prompt.

## 0.3.9

### All platforms

- **A refused segment is no longer retried for the whole outage window.**
  The download loop retried every failure for up to 3 minutes (backoff
  capped at 5 s), so one dead URL answering 4xx produced ~35 requests per
  track, and server-side ban rules (CrowdSec `http-probing`) count distinct
  refused paths. A 4xx other than 408/425/429 now gets two more tries at
  least 2 s apart (an expired link can come back renewed), then the segment
  gives up and the pipeline's own bounded retry takes over. Network errors
  and 5xx keep the long retry.

## 0.3.8

### Android

- **Slow decoder release (Realtek).** On some SoCs the vendor video service
  gives the decoder core back only seconds after `AMediaCodec_delete`, in
  its own process. A codec created sooner (an ABR switch the old codec
  cannot take in place, a retry, the next title) configures fine and then
  fails its first frame with `dequeueOutputBuffer -10000`, and so does
  every retry that comes too soon (seen on a TCL / RTD2875P in Crashlytics;
  Jellyfin Android TV #5908). `OMX.realtek.*` decoders, and any device where
  a fresh codec fails before its first frame within 6 s of a delete, now
  get their next direct codec no sooner than 4 s after the last delete
  (abortable). The error context reports `slow release (waited …ms,
  created …ms after a delete)`.

## 0.3.7

### Android

- **Safe decoder handoff on single-instance decoders.** A format switch the
  old codec cannot take in place (another codec, bit depth, HDR transfer, a
  bigger picture), a retry, or a new player right after the previous one
  used to create the new MediaCodec while the old one was stopped but not
  yet deleted (its last frames still queued). A stopped codec keeps its
  hardware instance, so on SoCs with one (4K) decoder instance the new one
  failed to create or configure (the Realtek pattern of Jellyfin Android TV
  #5908) and playback recovered only through a pipeline retry, or ended in
  a `decoder` error. Now the player asks the platform how many instances
  the decoder runs (`maxSupportedInstances`): with room for more nothing
  changes; with one it waits (up to 3 s, abortable) until the previous
  codec is deleted. A first attempt that still fails beside a previous
  codec switches the process to the safe handoff, waits and retries once in
  place (Dolby Vision excepted, it falls back to HEVC). The error context
  gains `max instances N`, `safe handoff learned`, `waited …ms for the
  previous codec` and `retried after the previous codec`.

## 0.3.6

### Android

- **A decoder error now says what happened.** The `detail` of a `decoder`
  error (and of any pipeline error the supervisor gives up on) carries the
  whole retry streak instead of only its last failure: the final error
  first (the `kind` is still derived from it), then `| gave up after N
  failure(s); decoded … dropped … frames; decoder "…"` and every earlier
  failure as `| #i at <pos>s: …` (the first one is kept even in a long
  streak, it is usually the cause). Each decoder failure names its phase
  (`decoder configure` / `decoder submit` / `decoder output`) and the
  decoder's own account of itself (`HwVideoDecoder::error_context`): on
  MediaCodec the concrete codec (`c2.amlogic.hevc.decoder`), the picture,
  direct or image-reader mode, the frame it got to, how many direct codecs
  of this process were open, and how long configure waited for the
  previous codec to release the video Surface (`(forced)` = it never did).
  A pipeline where both the download and the decoder failed reports both
  (`… (decoder also failed: …)`) instead of dropping the decoder half.
  The detail can still contain URLs from download errors; hosts that log
  it remotely should scrub it.

## 0.3.5

### iOS

- **Watch-party surface on the SwiftPM package**, the same API.
  `RustPlayer.setPlaybackRate(_:) -> Bool` (`playbackRateRange`
  0.5…2.0), `clockPosition()` → `ClockPosition(positionMs, advancing,
  rate)`, `resumeAfter(ms:)`, `RustPlayerDelegate.rustPlayer(_:readyAt:)`
  (the `ready` event, default no-op), and two `start` parameters,
  `startPositionMs` and `startPaused`, defaulted so existing callers are
  unchanged. C ABI: `rustplayer_player_create_ex2` (`create_ex` plus
  `start_position_ms` / `start_paused`; `create_ex` stays),
  `rustplayer_player_set_playback_rate`, `rustplayer_player_clock_position`
  (out pointers) and `rustplayer_player_resume_after`. A non-1.0 rate is
  still not tuned for the direct (HDR layer) output.

## 0.3.4

### Android

- **Watch-party surface on the AAR** (the 0.3.2 `Player` API, as the web
  package got in 0.3.3). `RustPlayer.setPlaybackRate(rate): Boolean`
  (false while audio goes out as a bitstream), `clockPosition()` →
  `ClockPosition(positionMs, advancing, rate)`, `resumeAfter(delayMs)`,
  `Listener.onReady(positionMs)`, and two trailing `start` parameters:
  `startPositionMs` (exact start, wins over `startFraction`) and
  `startPaused` (prime the pipeline, then wait for `play()` /
  `resumeAfter()`). Defaults keep existing callers unchanged.

## 0.3.3

### Web

- **Watch-party surface on the web package.** `RustPlayer.setPlaybackRate(rate)`,
  `clockPosition()` → `{ positionMs, advancing, rate }` and
  `resumeAfter(delayMs)` expose the 0.3.2 `Player` API, and the new
  `startPaused: true` option of `create` primes the pipeline (first frame,
  `ready` event) and waits for `play()` / `resumeAfter()`.

## 0.3.2

### All platforms

- **Playback rate.** `Player::set_playback_rate(f64)` (0.5–2.0,
  `MIN_PLAYBACK_RATE` / `MAX_PLAYBACK_RATE`) with pitch-preserving time
  stretch (WSOLA); the picture follows the audio-mastered clock. Built for
  small continuous corrections (watch-party drift), works across the range.
  Refused (`false`) while audio goes out as a bitstream (passthrough). At
  1.0 the audio and pacing paths are the unchanged originals; the stretcher
  only runs once another rate is set. Not yet tuned for the Apple direct
  (HDR layer) output, where a non-1.0 rate re-anchors the layer timebase
  every few frames.
- **`PlayerEvent::Ready { position }`**: the pipeline is primed at
  `position` (first frame at the target on screen, audio pre-roll queued),
  emitted once per pipeline build, also while paused (a paused seek ends in
  `Ready`). Bridge JSON: `{"type":"ready","position_ms":…}`. Hosts that
  match `PlayerEvent` exhaustively need an arm for it.
- **`Player::clock_position()`** → `ClockPosition { position, advancing,
  rate }`: the media position audible now (master clock), finer than
  `position()` (last rendered frame).
- **`Player::resume_after(delay)`**: resume so the current position becomes
  audible `delay` from now (output latency taken off); cancelled by any
  pause / resume / seek. For synchronised starts across devices.
- Conformance harness: `--rate <r>` and `--mute` (the beep tap reads the PCM
  before the volume stage).

## 0.3.1

### All platforms

- **Subtitle font cache.** The fonts a manifest lists for an ASS track
  (DVB font download) now download in parallel, and with
  `Player::set_font_cache_dir` (Android `RustPlayer.fontCacheDir`, iOS
  `RustPlayer.fontCacheDirectory`) they are kept on disk, so the next
  episode naming the same font reads it from there. Off by default; the
  host bounds the folder (oldest by modification time). See
  `PLAYER_INTEGRATION.md` §9.
- The same subtitle font added twice (a track picked again) is no longer
  kept twice in memory.

## 0.3.0

### All platforms

- **wgpu 30.** The renderer moves to the Preclikos wgpu fork at tag
  `v30.0.1-fork` (upstream 30.0.1 plus the Android GLES present hook, the
  Vulkan AHardwareBuffer extensions and the Win32 external semaphore; the
  other former fork patches are upstream now). Imported decoder textures
  keep the wrap state wgpu 29 used, so rendering is unchanged.
- Dependency refresh: `harfrust` 0.15 and `skrifa` 0.49 (ASS shaping and
  font reading; output unchanged against the libass reference frames),
  lockfile patch updates.

### Desktop hosts

- **Hosts that share the wgpu device move to wgpu 30 with this tag.** A
  Slint host needs Slint 1.18 with `unstable-wgpu-30` (`require_wgpu_30`,
  `slint::wgpu_30`) and `[patch.crates-io] wgpu = { git =
  "https://github.com/Preclikos/wgpu.git", tag = "v30.0.1-fork" }`. wgpu 30
  API changes a host hits: `RequestAdapterOptions::apply_limit_buckets`,
  `SurfaceConfiguration::color_space`, `queue.present(surface_texture)`,
  `Option` vertex buffer slots, `get_mapped_range()` returning a `Result`.
- **`ffmpeg-sys-next` is held at exactly 9.0.0.** 9.0.1 generates bindings
  that do not compile on Windows. Hosts that depend on the player get the
  pin with this tag; on an older tag, run
  `cargo update -p ffmpeg-sys-next --precise 9.0.0` after a `cargo update`.

## 0.2.32

### Android, Windows, Linux

- **Representations the decoder cannot play are removed before playback.**
  `prepare()` now asks the hardware decoder the player will use about every
  video representation and drops the ones it refuses, so they never reach
  track selection, ABR or the host's track list (the web build already does
  this with `isConfigSupported`). Android asks `MediaCodecList` for
  the decoder `createDecoderByType` picks (`areSizeAndRateSupported`, and a
  Main10 / High 10 profile for 10-bit); Windows asks the D3D11 video device
  on the renderer's GPU (profile, output format, a decoder created at the
  picture size); Linux asks VAAPI (profile, VLD entrypoint, surface size
  limits). On a device without a 4K decoder (the report came from a Lenovo
  Tab M10 Plus Gen 3) the 4K rung is removed instead of failing when ABR or
  a rebuild reaches it. Only a definite "no" removes a
  representation, and a probe that refuses every one removes none. Logged
  as `[support] ...`. Known gaps in `docs/KNOWN_ISSUES.md`.

### All platforms

- **`Error` is sent at the moment of the failure again**, as before 0.2.31.
  Holding a pipeline failure back when a seek or track switch restarted
  playback hid real decoder failures from the host; the 0.2.31 change is
  reverted.

## 0.2.31

### All platforms

- **`Error` only when playback really ends.** A video pipeline that failed
  for good (retries exhausted, or a failure during an ABR switch) reported
  `PlayerEvent::Error` at once, even when a seek or track switch that came
  in meanwhile restarted playback from its position a moment later. Hosts
  that show `Error` as fatal then blocked a film that played on (reported
  on an audio switch on a Lenovo Tab M10 Plus Gen 3). The failure is now
  reported after the pipeline has stopped, and only when no restart
  follows; otherwise it is logged (`failure superseded by a restart`).

## 0.2.30

### Android

- **Devices without OpenGL ES 3.0 play.** When the GPU renderer cannot
  start (GLES 2.0-only GPUs such as Mali-450 in the Mi Box 4) and the host
  passes a video Surface, the player now runs without a GPU: MediaCodec
  renders the picture into the video Surface as in normal direct mode, and
  subtitles (SRT, VTT and ASS) are composited by the CPU into the overlay
  window, with the same placement and look as on the GPU path.
  `onError("gpu_unsupported", …)` is now reported only when `start` got no
  video Surface. See `docs/KNOWN_ISSUES.md` for the limits of this mode.

## 0.2.29

### Android

- **Devices without OpenGL ES 3.0 report it instead of doing nothing.**
  The renderer needs OpenGL ES 3.0; on GLES 2.0-only GPUs (Mali-450 in
  older Amlogic TV boxes such as the Mi Box 4 on Android 9) no player could
  be created and the host got no callback at all. `RustPlayer.start` now
  reports `onError("gpu_unsupported", detail)` (new
  `PlayerErrorKind::UnsupportedGpu`) and `isStarted` stays false. The error
  is permanent for the device: show an "unsupported device" message or use
  another player (see `docs/KNOWN_ISSUES.md`).

### All platforms

- `PlayerErrorKind` has a new variant, `UnsupportedGpu`; Rust hosts that
  match it exhaustively need an arm for it.

## 0.2.28

### Android

- **The passthrough clock runs between audio timestamps.** With E-AC-3 /
  AC-3 passthrough the clock stood on the last `AudioTimestamp` until the
  next one arrived, so the picture ran up to one timestamp period behind
  the sound (0–32 ms on a Google TV Streamer, more on outputs that update
  their timestamps rarely, such as eARC to an AV receiver). The position
  is now carried forward from the timestamp's instant, as ExoPlayer does;
  the guard against the too-early timestamps right after `play()` stays.
  The verbose `[audio-pt] played_ms` line reports the timestamp age.

## 0.2.27

### Android

- **Video decoders are sized for the largest picture of the ladder.** The
  player now sets `max-input-size` on every video decoder (ExoPlayer's HEVC
  rule, at least 1 MiB). Before, the decoder chose its own input buffer
  size, and a sample larger than that buffer was cut without a word: the
  decoder then concealed the missing slices from older pictures, which
  shows as horizontal bands of stale, differently bright image. Dolby
  Vision decoders on TV SoCs are the ones most likely to choose a small
  default. A sample that still does not fit is logged once per codec
  (`[mc] input sample … truncated, picture corrupt`).

## 0.2.26

### All platforms

- **The A/V drift gauge no longer creeps with every pause.** `Stats.av_drift_ms`
  (and the HEALTH log line) measured the picture's wall clock against the
  audio output across pauses and stalls, but the two stop and restart a few
  tens of ms apart, and each hold left that difference in the gauge: on a
  Google TV Streamer it read -115 ms after the first pause and -1420 ms
  after 40. Lip-sync itself was unaffected (measured with the in-engine
  probe: -13..-57 ms before and after pauses of 30 s to 10 min). The gauge
  now starts a new baseline after every pause or stall.

## 0.2.25

### Android

- **No more diagonal streaks on animated ASS subtitles.** On devices whose
  GL runs on ANGLE over Vulkan (Galaxy S25 FE), the newest karaoke syllable
  and rotating text were drawn with diagonal streaks: the driver read the
  last vertex of the subtitle mask buffer as zeros, folding that image's
  second triangle to the frame's corner. The buffer now carries a spare
  vertex past the last one drawn.
- Subtitle textures upload with their own pixel-unpack state instead of
  whatever the renderer's last texture upload left set.

### All platforms

- **A styled subtitle track loads completely or reports why not.**
  Selecting an ASS track holds playback until its script and fonts are in,
  with no 10 s cut-off any more (the HTTP client's timeouts and retry policy
  bound the wait). When the script or a font the manifest marks essential
  does not download, or the script does not parse, playback goes on
  without the track and the host gets the new, non-fatal
  `PlayerEvent::SubtitleTrackFailed { representation_id, kind, detail }`
  (bridge JSON `subtitle_track_failed`, with `kind` like `error`'s). A
  single-file WebVTT track that does not download reports the same way.

## 0.2.24

### All platforms

- **ASS lines no longer climb the screen.** Picking a subtitle track twice
  (an automatic pick and then the host's, or the same track again) left two
  downloads running; both queued their cues, so every event was on screen
  twice and collision stacking pushed one copy above the other, a bit
  further each frame (desktop and web hosts; libass/VLC were fine). A
  download started for an older selection now queues nothing, the overlay
  keeps each cue once, and the renderer each event once.
- **Buffering while a styled track downloads.** Selecting an ASS track holds
  playback (`Buffering { TrackSwitch }`) until its script and fonts are in,
  instead of playing on with no subtitles or fallback faces; at most 10 s,
  then it plays on and the subtitles appear when ready. A host `pause()`
  during the hold stays paused.

### Tests and tooling

- `examples/desktop`: `t <i>` picks a manifest subtitle track, `t off`
  turns subtitles off.

## 0.2.23

### Web (web only)

- The npm package ships `snippets/` (the ASS worker's module locator), so
  0.2.22's package resolves in bundlers; a module loaded from a `blob:` /
  `data:` URL renders ASS on the page's thread instead of failing.

## 0.2.22

### All platforms

- **ASS frames are blended on the GPU.** The worker no longer flattens a
  frame into RGBA: it packs every image's 8-bit coverage into one atlas and
  hands the overlay a triangle list (`ass::Layers`); one premultiplied draw
  blends them in paint order (wgpu: desktop, web, Apple, Android; the
  Android GLES present path too). A quarter of the upload, and the per-pixel
  blend is gone from the CPU: on the Google TV Streamer and the Chromecast
  with Google TV the frame preparation went from 6–8 ms to 1–2 ms, and in
  the browser a karaoke OP no longer adds video judder. Frames whose masks
  don't fit a 2048² atlas are still flattened on the CPU.
- **Composite cache (libass).** A run of glyphs that comes back with the
  same bitmaps at the same relative places, blur, border and shadow reuses
  its blurred / combined bitmaps, only moved: colour, alpha, karaoke and
  position animation (75 % of runs in a typeset karaoke OP). Glyph bitmaps
  from the cache are no longer copied into each run.
- **Faster `\blur`.** Large blurs go libass's way: the bitmap is halved
  with libass's [1 5 10 10 5 1] filter, blurred small and doubled back, so
  the cost per pixel no longer grows with the radius (the pyramid's own
  spread is measured and taken off the small blur — goldens and libass's
  blur regressions unchanged). The vertical pass gathers one output row at
  a time instead of scattering into many (memory-bound on 32-bit ARM).
  Desktop: big blurred drawings 6.0 → 2.4 ms per frame.
- **Less work per glyph.** Shaping plans are compiled once per face /
  script / language / features instead of for every run of every frame;
  the renderer's maps use FxHash (SipHash was slow on 32-bit ARM); a
  glyph's control box is computed once, a border's once per stroke. A
  karaoke OP on the Google TV Streamer: 26 → 20 ms per frame.
- `[subs/ass] perf` also reports the composite cache hit rate.

### Web

- **ASS subtitles render in a Web Worker.** The browser build used to
  render ASS frames on the page's one thread, in the draw path, next to the
  video. A dedicated worker now runs the same renderer (a second instance
  of the module, started from a Blob URL — nothing extra to serve) and
  hands frames back as GPU masks, transferred. The heaviest stress frame
  renders at full resolution with no extra video judder over playback
  without subtitles. `assWorker: false` keeps the old behaviour,
  `assWorkerModuleUrl` points the worker at `rustplayer.js` when a bundler
  moved it. Engine side: `Player::set_ass_offload` /
  `ass_render::AssOffload` (native players keep their render thread).

### Android

- The GLES present path blended subtitle bitmaps as straight alpha although
  they are premultiplied (semi-transparent edges came out too dark).

### Docs

- `docs/examples/ass-reference.mpd`: a complete reference manifest with
  two ASS tracks and DVB font descriptors (required and optional).

## 0.2.21

### All platforms

- **ASS: every event shows.** The overlay kept only the last 5000 cues, so
  in a typeset script (10–20k events: one per sign per frame) everything
  before them never appeared. ASS tracks are no longer capped; other
  tracks only past 100 000 cues (endless live text).
- **ASS animation per video frame.** Animated frames are rendered for each
  video frame instead of a fixed 30 Hz tick, and the worker prefetches the
  frame its measured render time can still make — also for frame-by-frame
  signs (a new event every frame) — instead of finishing frames just after
  their draw. On the Galaxy S21 nearly every draw now has its own frame.
- **ASS render cost.** A busy frame renders on up to three more threads;
  glyph bitmaps are cached across frames (libass's bitmap cache); glyphs
  that cannot reach the frame are not rasterized (a page of text, a long
  `\move` from off screen: 6.4 s → 0.17 s per frame); the gaussian `\blur`
  is fixed point; the final flatten runs in bands. Frames render at most
  1920×1080, and at down to half resolution while animation frames take
  longer than two video frames (weak TV sticks: softer, not slower signs).
  The ASS threads run at low priority on Android. Desktop: a karaoke OP
  with 580 events per frame went from 7.8 to 2.3 ms per frame.
- **Web:** the browser renders ASS frames in the draw path (no threads);
  that path now feeds the same render-time average, so the prefetch and the
  render scale work there too, and the scale steps down already at half a
  video frame (the frame also delays the video on the page's only thread).
- `[subs/ass] perf` log line every 5 s while ASS is on screen.
- **MPD parsing.** `Representation@id` may be any string (it had to be a
  number); `mimeType` / `codecs` on the AdaptationSet apply to its
  Representations; `contentType` is derived from `mimeType` when missing.
  The documented ASS AdaptationSet example failed on all three.
- **Base URL of a manifest at the server root** no longer comes out with a
  double slash (`http://host//seg.mp4`), and the manifest's query string is
  not part of it.

### Android

- armeabi-v7a builds with NEON (required by the ABI): loops vectorize on
  32-bit ARM TV boxes.

### Tests and tooling

- `libass_regression`: libass's own regression suite against the renderer
  (`ASS_REGRESSION=<libass-tests>/regression`); 89 of 103 frames match.
- `bench_script`: per-frame render benchmark of a script
  (`ASS_BENCH`, `ASS_PROFILE` phase timings).

## 0.2.20

### All platforms

- **ASS subtitles no longer blink.** The overlay drew nothing for a frame
  whose ASS bitmap the worker hadn't finished — every animation tick it
  fell behind on, and every event that started or ended mid-tick (the
  prefetch only covers the next tick boundary). Because one bitmap holds
  everything on screen, static dialogue under an animated sign blinked
  with it. Until the wanted frame is baked, the latest finished frame from
  the last second stays up (only while events are active, never one from
  after the playhead), the way async libass renderers keep their last
  canvas.

## 0.2.19

### All platforms

- **ASS/SSA subtitles, styled.** A libass-compatible renderer in pure Rust
  (harfrust shaping, skrifa outlines, zeno rasterization; builds for every
  target including wasm): styles, `\pos`/`\move`/`\org`, 3D rotation and
  shear, `\clip`/`\iclip` with rectangles or drawings, `\p` drawings,
  borders, shadows, `\blur`/`\be`, opaque boxes, `\fad`/`\t` animation,
  karaoke, collision stacking, `WrapStyle` 0–3, right-to-left text,
  vertical `@Font` text, the script's `[Fonts]`. Golden tests against libass
  frames (`player/tests/ass_golden`, `scripts/ass_golden.sh`). See
  `PLAYER_INTEGRATION.md` §9.
- ASS tracks from a manifest: a text AdaptationSet with `codecs="ass"` /
  `mimeType="text/x-ssa"` and a single file; fonts listed with DVB font
  download descriptors (`urn:dvb:dash:fontdownload:2014`, any number per
  track) are fetched before the track's first frame.
- Sidecar `.ass`/`.ssa` files through `add_external_subtitle_track`
  (`SubtitleFormat::Ass`, detected from the header, charset detected).
- `Player::add_subtitle_font(bytes)`: fonts for ASS scripts from the host
  (TTF/OTF/TTC).
- `VttCue::ass` links a cue to its ASS event (`player::ass`); its `text` /
  `layout` are a plain rendering for sinks that draw text only.

### Desktop

- Test shell: drop a subtitle or font file on the window; `subfile
  <path>` takes paths with spaces; `subfonts <dir>`;
  `RUST_PLAYER_SUB_FONTS=<dir>`.

## 0.2.18

### All platforms

- **`open_url` starts a fresh session on a reused `Player`.** The next item
  plays from the start (or from `set_start_position`, set after `open_url`)
  instead of from where the previous one stopped: picking tracks before the
  first frame no longer rebuilds at the previous stream's position,
  `position()` reads 0 right after `open_url`, a resume position parked by a
  failed previous stream is dropped, and track selections from the old
  manifest are cleared. Hosts that build a new `Player` per item (the
  Android, iOS and web shells) were not affected. See
  `PLAYER_INTEGRATION.md` §2.

### Tests and tooling

- Unit tests for a reused `Player` (offline manifest, null video sink).

## 0.2.17

### Desktop (Windows)

- **Vulkan renderer with zero-copy D3D11VA frames.** A desktop host can run
  the player on wgpu's Vulkan backend; decoding stays on D3D11VA. Decoded
  frames are copied into a small pool of shared textures, each imported into
  Vulkan once (`VK_KHR_external_memory_win32`), and the queue waits for the
  copy on the GPU through the D3D11 fence imported as a timeline semaphore
  (`VK_KHR_external_semaphore_win32`); drivers without the semaphore
  extension fall back to a CPU wait. DX12 stays the default and is unchanged.
  Hosts that create the wgpu device themselves (`Player::new_offscreen`)
  request `Features::VULKAN_EXTERNAL_MEMORY_WIN32` on Vulkan — see
  `PLAYER_INTEGRATION.md` §3.1.1.
- The D3D11VA decoder opens on the renderer's GPU on both backends (adapter
  LUID from DX12 or from `VkPhysicalDeviceIDProperties`).
- wgpu fork: `Queue::add_wait_semaphore` (Vulkan), and
  `VK_KHR_external_semaphore_win32` enabled when the driver has it.

### Android

- The 5 s audio-writer heartbeat and the playback-position-jump line log at
  debug level (verbose) instead of info.

### Tests and tooling

- GPU test of the D3D11 → Vulkan import (six NV12 frames through the pool,
  read back plane by plane, byte-exact).
- `examples/desktop-slint`: `--backend vulkan|dx12` (Vulkan by default on
  Windows).

## 0.2.10 – 0.2.16 (summary)

- **Subtitles (desktop, web, Apple):** one cue texture, reused and only grown,
  instead of a new texture for every cue size; GPU regression test.
- **Logs:** the periodic diagnostics (`[vsync] f#N`, `[watchdog gen]`,
  `[sidx]`, `[dec] seg done`) log at debug level, so host log files only
  get events.
- **`examples/desktop-slint`:** the in-app composition desktop hosts use —
  Slint (FemtoVG on wgpu) and the player on one shared device, frames handed
  over as `slint::Image::try_from`; UI-present gauge next to the player's
  stats, JSON summary per run (`--sub`, `--ui-load-ms`, `--no-play`).
- **`examples/desktop`:** `subfile <path> [offset_ms]` console command loads a
  sidecar `.vtt`/`.srt`.
- **CI:** the conformance run also triggers on `Cargo.lock` / `Cargo.toml`,
  and the release gate counts them — a dependency bump needs its own green
  run.

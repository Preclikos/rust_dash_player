// Android MediaCodec-based HwVideoDecoder. Zero-copy via:
//
//   AMediaCodec
//     ── decoded output ──▶ Surface (AImageReader::window())
//                              │
//                              ▼
//                          AImageReader::acquire_latest_image()
//                              │
//                              ▼
//                          AImage::hardware_buffer()  →  AHardwareBuffer
//
// The AHB is then imported into Vulkan as VkImage via
// VK_ANDROID_external_memory_android_hardware_buffer, and the resulting
// VkImage becomes a `wgpu::Texture` (same pattern as `video_vaapi.rs`'s
// DMA-BUF path and `video_directx.rs`'s D3D11 shared-handle path).
//
// The CPU never touches the pixels; this is what makes 4K HEVC playback
// viable on Android.

#![cfg(target_os = "android")]

use std::sync::Arc;
use std::time::Duration;

use ndk::hardware_buffer::HardwareBufferUsage;
use ndk::media::image_reader::{AcquireResult, ImageFormat, ImageReader};
use ndk::media::media_codec::{
    DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
};
use ndk::media::media_format::MediaFormat;

use crate::parsers::hevc;
use crate::parsers::mp4::hevc_nalu_bodies;

use super::{
    AndroidHardwareBufferFrame, DecodedVideoFrame, DecoderError, HdrFrameMeta, HwVideoDecoder,
    PlatformFrame, SendableAhb, VideoCodec, VideoDecoderParams,
};

pub struct MediaCodecDecoder {
    // ImageReader owns the consumer surface. It's behind Arc so we can
    // hold a stable reference for the lifetime of the codec — MediaCodec
    // keeps the Surface internally too via its NativeWindow.
    reader: Option<Arc<ImageReader>>,
    codec: Option<MediaCodec>,
    /// Direct mode (raw FFI codec rendering into the app's video Surface).
    /// Mutually exclusive with `codec`/`reader`.
    direct: Option<Arc<SharedDirectCodec>>,
    /// `ANativeWindow*` (as usize) for direct mode; 0 = ImageReader mode.
    direct_window: usize,
    width: u32,
    height: u32,
    last_decoded_pts_us: i64,
    decoded_frame_idx: u64,
    /// Stamped onto every decoded frame (from configure params).
    color: crate::decoders::VideoColorInfo,
    /// HDR10+ dynamic metadata parsed from the SEI of submitted samples,
    /// keyed by the sample's pts so it can be re-attached to the decoded
    /// frame on output (MediaCodec doesn't carry SEI through the Surface
    /// path). Bounded — see submit().
    pending_hdr_meta: std::collections::BTreeMap<i64, HdrFrameMeta>,
    /// Static mastering-display / MaxCLL metadata (usually only on IDR
    /// SEIs) — the fallback for frames without a dynamic entry.
    static_hdr_meta: Option<HdrFrameMeta>,
    /// Last MaxCLL (content light level) seen, persisted across frames. Some
    /// streams carry MaxCLL and the mastering-display SEI on ALTERNATING
    /// frames, so recomputing peak = MaxCLL.or(mastering) per frame made it
    /// flip-flop (and re-log). Once MaxCLL is seen we keep it — it's the
    /// tonemap-relevant peak — and only fall back to mastering until then.
    seen_max_cll_nits: Option<f32>,
    /// Keep Dolby Vision RPU/EL NALs in the bitstream (platform DV
    /// decoder configured — it needs them). False = strip them (plain
    /// HEVC decoders may choke on unspecified NAL types).
    keep_dv_nalus: bool,
    /// Pipeline stop signal. The input-buffer and image waits check it so a
    /// teardown (seek/track-switch) doesn't leave the decode task wedged in
    /// them while the codec is being torn down.
    stop_signal: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Direct mode, in-place ABR switches (ExoPlayer's codec reuse): the
    /// mime the codec was created for, whether it supports
    /// `adaptive-playback`, the picture size it was configured to accept and
    /// the Dolby Vision profile. See `try_reconfigure`.
    direct_mime: &'static str,
    adaptive: bool,
    max_size: (u32, u32),
    dovi_profile: Option<u8>,
    /// VPS/SPS/PPS (Annex-B) of the representation switched to in place,
    /// sent in front of its first sample.
    pending_csd: Option<Vec<u8>>,
    /// A sample has already been cut to the input buffer (warned once per codec).
    truncation_warned: bool,
    /// For [`HwVideoDecoder::error_context`]: the concrete codec
    /// (`c2.amlogic.hevc.decoder`, or the mime before one was created), the
    /// picture it was configured for, and how long configure waited for the
    /// previous direct codec to let go of the video Surface (`forced` = it
    /// never did and we configured anyway).
    codec_label: String,
    configured_size: (u32, u32),
    surface_wait_ms: u32,
    surface_forced: bool,
    /// Black frame put on a window a previous codec rendered into: its
    /// duration, or why it failed. None when not needed.
    window_clear: Option<Result<u64, String>>,
    /// The safe handoff (see [`MediaCodecDecoder::configure_direct`]): how
    /// many instances the platform says its decoder for this mime can run
    /// (`None` = unknown), how long configure waited for a previous codec to
    /// be deleted, and whether a first attempt failed beside one.
    max_instances: Option<i32>,
    prev_codec_wait_ms: u32,
    retried_alone: bool,
    /// The platform's decoder for this mime (from the codec list, before
    /// one is created), for the slow-release rule below.
    decoder_hint: String,
    /// When this decoder's direct codec was created (uptime ms; 0 = none),
    /// and how long configure held off for a slow release.
    created_ms: u64,
    slow_release_wait_ms: u32,
    /// Direct mode: a free input buffer taken by `try_submit` for the sample
    /// that `submit` queues next.
    input_slot: Option<usize>,
    /// Direct mode: how long the codec has refused input without giving output.
    input_wait: Option<super::input_wait::InputWait>,
}

/// Learned in this process: a decoder refused to start while a previous
/// codec was still alive, although it claimed room for more instances
/// (`maxSupportedInstances` is not reliable on every vendor). From then on
/// every direct configure takes the safe handoff.
static EXCLUSIVE_LEARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `(decoder name, maxSupportedInstances)` per mime, looked up once (JNI walk
/// of the codec list).
static MAX_INSTANCES: std::sync::Mutex<Vec<(String, Option<(String, i32)>)>> = std::sync::Mutex::new(Vec::new());

/// Slow release: the vendor video service gives the decoder core back only
/// seconds after `AMediaCodec_delete`, in its own process, where none of our
/// counters see it. A codec created before that configures fine and then
/// fails its first frame (`dequeueOutputBuffer -10000`), and so does every
/// retry that comes too soon. Learned: a fresh codec that fails before its
/// first frame shortly after a previous delete. (Realtek was assumed to be
/// such a device until 0.3.11; its real cause is the used window, see
/// [`super::window_clear`].)
static SLOW_RELEASE_LEARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A direct codec configured with ABR headroom (`max-width`/`max-height`
/// above the picture) failed to configure or start. A TV decoder that shares
/// its hardware with the set's own tuner reserves for the maximum size and
/// can fail for lack of resources (MediaTek TV: `acquireVdecResource ...
/// not enough`, then `AMediaCodec_start` -> INSUFFICIENT_RESOURCE) where the
/// picture's own size would fit. From then on this process asks for the
/// picture size only; an ABR switch to a larger picture rebuilds the codec.
static ADAPTIVE_HEADROOM_REFUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Content frame rate of the current title (MPD `@frameRate`) in milli-fps;
/// 0 = unknown. Set per `play()` via [`set_content_fps`].
static CONTENT_FPS_MILLI: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Tell the decoders the content frame rate of the title about to play
/// (`None` when the MPD does not say). It goes into the codec format as
/// `frame-rate`: without it a MediaTek TV decoder reserves for 60 fps and
/// refuses 2160p for lack of resources (`acquireVdecResource ... not
/// enough`, `AMediaCodec_start` -> INSUFFICIENT_RESOURCE) on a set that
/// decodes 2160p at the content's real 24 fps fine.
pub fn set_content_fps(fps: Option<f32>) {
    let milli = fps.filter(|f| f.is_finite() && *f > 0.0).map_or(0, |f| (f * 1000.0).round() as u32);
    CONTENT_FPS_MILLI.store(milli, std::sync::atomic::Ordering::Release);
}

/// Uptime (ms) of the last direct `AMediaCodec_delete` of this process; 0 = none yet.
static LAST_DIRECT_DELETE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How long after a delete a slow-release device gets its next codec.
const SLOW_RELEASE_COOLDOWN_MS: u64 = 4_000;

/// A fresh codec failing before its first frame this soon after a delete
/// counts as a slow release.
const SLOW_RELEASE_SUSPECT_MS: u64 = 6_000;

/// How long the safe handoff waits for a previous codec to be deleted. Its
/// last frames leave the queue within a frame or two while playing; past
/// this something holds them (paused) and we go ahead as before.
const PREV_CODEC_WAIT_MS: u32 = 3_000;

/// Direct codecs of this process alive right now (created, not yet
/// `AMediaCodec_delete`d). More than one at a decoder error means our own
/// previous pipeline still held the hardware when the new one started.
static OPEN_DIRECT_CODECS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

// ---------------------------------------------------------------------------
// Direct mode: MediaCodec renders straight into the host's video Surface.
// Raw ndk_sys FFI — the safe `ndk` wrapper hides the output-buffer index,
// which is exactly what the deferred timed release needs.
// ---------------------------------------------------------------------------

/// [C2] Serializes direct codecs on the shared video Surface: only ONE codec
/// may own the `ANativeWindow` producer connection at a time. A new codec must
/// wait until the previous one's `AMediaCodec_delete` (in
/// `SharedDirectCodec::drop`) has released the connection — otherwise it
/// configures into a half-released Surface and emits NO output (`produced=0`),
/// which stalls forever (`video_ready` never fires → av_sync blocks). Held for
/// the codec's whole lifetime; released in Drop.
static DIRECT_WINDOW_BUSY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The codec shared between the decoder (input/dequeue side) and in-flight
/// frames (release side). AMediaCodec is not documented thread-safe, so
/// every call goes through `call_lock`; each call is microseconds.
pub struct SharedDirectCodec {
    raw: *mut ndk_sys::AMediaCodec,
    call_lock: std::sync::Mutex<()>,
    /// Set before stop() during teardown — release handles become no-ops
    /// (their buffer indices died with the stop).
    stopped: std::sync::atomic::AtomicBool,
    /// Our own `ANativeWindow` reference for the codec's whole life, taken
    /// while the pipeline's lease guaranteed the window was alive and
    /// released only after `AMediaCodec_delete`.
    window: std::sync::atomic::AtomicPtr<ndk_sys::ANativeWindow>,
    /// Coded size, for the placeholder surface while the host has none.
    size: (i32, i32),
    /// Placeholder consumer the codec renders into while the host's video
    /// Surface is gone (see [`park_direct_output`]); dropped on the next
    /// real window.
    placeholder: std::sync::Mutex<Option<ImageReader>>,
    /// Output buffers released while the output surface was being switched
    /// (index, present time; `None` = drop), and whether a switch is running.
    /// `setOutputSurface` holds `call_lock` for milliseconds (up to ~9 ms on
    /// the Streamer at Home). Rather than block on it for each frame it
    /// releases meanwhile, the render thread hands the release over and the
    /// switching thread performs it right after the switch. Both sides go
    /// through this mutex, so a release can never be left behind.
    deferred: std::sync::Mutex<(bool, Vec<(usize, Option<i64>)>)>,
    /// Since when (`uptime_ms`) the codec has been refusing input; 0 = it
    /// takes input. With no decoded frame waiting, a refusal means every
    /// output buffer is out (queued in SurfaceFlinger or held by us): the
    /// release lead is starving the decoder (see `crate::present_lead`).
    input_blocked_since_ms: std::sync::atomic::AtomicU64,
    /// Output buffers dequeued and not released yet (channel, renderer).
    output_held: std::sync::atomic::AtomicU32,
    /// Set by [`stop`](Self::stop), reported when the codec is deleted.
    teardown: std::sync::Mutex<Option<Teardown>>,
}

/// Monotonic ms since the first call, offset by 1 so 0 can mean "unset".
fn uptime_ms() -> u64 {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64 + 1
}

/// The decoder `createDecoderByType(mime)` takes (the first one
/// `MediaCodecList(REGULAR_CODECS)` lists for the mime), looked up once per
/// process: walking the codec list costs ~0.2 s per walk on a Google TV
/// Streamer (binder calls into the media service).
struct DecoderCaps {
    name: String,
    video: jni::refs::Global<jni::objects::JObject<'static>>,
    profiles: Vec<i32>,
}

/// `None` when the lookup itself failed (asked again next time),
/// `Some(None)` when no decoder handles the mime.
fn decoder_caps(mime: &'static str) -> Option<Option<Arc<DecoderCaps>>> {
    use jni::objects::{JObjectArray, JString};
    static FOUND: std::sync::Mutex<Vec<(&'static str, Option<Arc<DecoderCaps>>)>> = std::sync::Mutex::new(Vec::new());
    if let Some((_, caps)) = FOUND.lock().unwrap().iter().find(|(m, _)| *m == mime) {
        return Some(caps.clone());
    }
    let ctx = ndk_context::android_context();
    let vm = unsafe { jni::JavaVM::from_raw(ctx.vm().cast()) };
    let found = vm
        .attach_current_thread(|env| -> Result<Option<DecoderCaps>, jni::errors::Error> {
            // MediaCodecList(REGULAR_CODECS = 0)
            let list = env.new_object(jni::jni_str!("android/media/MediaCodecList"), jni::jni_sig!("(I)V"), &[0i32.into()])?;
            let infos = env
                .call_method(&list, jni::jni_str!("getCodecInfos"), jni::jni_sig!("()[Landroid/media/MediaCodecInfo;"), &[])?
                .l()?;
            let infos = env.cast_local::<JObjectArray>(infos)?;
            for i in 0..infos.len(env)? {
                let info = infos.get_element(env, i)?;
                if env.call_method(&info, jni::jni_str!("isEncoder"), jni::jni_sig!("()Z"), &[])?.z()? {
                    continue;
                }
                let types = env
                    .call_method(&info, jni::jni_str!("getSupportedTypes"), jni::jni_sig!("()[Ljava/lang/String;"), &[])?
                    .l()?;
                let types = env.cast_local::<JObjectArray>(types)?;
                let mut handles = false;
                for t in 0..types.len(env)? {
                    let element = types.get_element(env, t)?;
                    let jt = env.cast_local::<JString>(element)?;
                    if jt.try_to_string(env)?.eq_ignore_ascii_case(mime) {
                        handles = true;
                        break;
                    }
                }
                if !handles {
                    continue;
                }
                let name = env
                    .call_method(&info, jni::jni_str!("getName"), jni::jni_sig!("()Ljava/lang/String;"), &[])?
                    .l()?;
                let name = env.cast_local::<JString>(name)?.try_to_string(env)?;
                let jmime = env.new_string(mime)?;
                let caps = env
                    .call_method(
                        &info,
                        jni::jni_str!("getCapabilitiesForType"),
                        jni::jni_sig!("(Ljava/lang/String;)Landroid/media/MediaCodecInfo$CodecCapabilities;"),
                        &[(&jmime).into()],
                    )?
                    .l()?;
                let video = env
                    .call_method(
                        &caps,
                        jni::jni_str!("getVideoCapabilities"),
                        jni::jni_sig!("()Landroid/media/MediaCodecInfo$VideoCapabilities;"),
                        &[],
                    )?
                    .l()?;
                if video.is_null() {
                    return Ok(None);
                }
                let mut profiles = Vec::new();
                let levels = env
                    .get_field(
                        &caps,
                        jni::jni_str!("profileLevels"),
                        jni::jni_sig!("[Landroid/media/MediaCodecInfo$CodecProfileLevel;"),
                    )?
                    .l()?;
                if !levels.is_null() {
                    let levels = env.cast_local::<JObjectArray>(levels)?;
                    for l in 0..levels.len(env)? {
                        let pl = levels.get_element(env, l)?;
                        profiles.push(env.get_field(&pl, jni::jni_str!("profile"), jni::jni_sig!("I"))?.i()?);
                    }
                }
                let video = env.new_global_ref(&video)?;
                return Ok(Some(DecoderCaps { name, video, profiles }));
            }
            Ok(None)
        });
    let caps = match found {
        Ok(found) => found.map(Arc::new),
        // A JNI failure is not an answer: ask again next time.
        Err(e) => {
            log::warn!("[support] {mime}: codec list lookup failed: {e}");
            return None;
        }
    };
    match &caps {
        Some(c) => log::info!("[support] {mime} decodes on {}", c.name),
        None => log::info!("[support] no decoder for {mime}"),
    }
    FOUND.lock().unwrap().push((mime, caps.clone()));
    Some(caps)
}

/// Whether the decoder this player will use can play `need` (see
/// `decoders::support`), asked like ExoPlayer asks it:
/// `areSizeAndRateSupported` (`isSizeSupported` without a frame rate) and,
/// for 10-bit, a Main10 / High 10 profile. `None` when the question could not
/// be asked.
pub(crate) fn probe_video(need: &super::support::VideoNeed) -> Option<bool> {
    use super::support::VideoCodecNeed;
    // MediaCodecInfo.CodecProfileLevel: HEVCProfileMain10, Main10HDR10,
    // Main10HDR10Plus; AVCProfileHigh10.
    const HEVC_MAIN10: [i32; 3] = [0x2, 0x1000, 0x2000];
    const AVC_HIGH10: [i32; 1] = [0x10];
    let (mime, ten_bit_profiles): (&'static str, &[i32]) = match need.codec {
        VideoCodecNeed::Hevc => ("video/hevc", &HEVC_MAIN10),
        VideoCodecNeed::Avc { .. } => ("video/avc", &AVC_HIGH10),
    };
    let caps = match decoder_caps(mime)? {
        Some(c) => c,
        None => return Some(false),
    };
    let ctx = ndk_context::android_context();
    let vm = unsafe { jni::JavaVM::from_raw(ctx.vm().cast()) };
    let (w, h) = (need.width as i32, need.height as i32);
    let size_ok = vm
        .attach_current_thread(|env| -> Result<bool, jni::errors::Error> {
            match need.fps() {
                Some(fps) => env
                    .call_method(
                        caps.video.as_obj(),
                        jni::jni_str!("areSizeAndRateSupported"),
                        jni::jni_sig!("(IID)Z"),
                        &[w.into(), h.into(), fps.into()],
                    )?
                    .z(),
                None => env
                    .call_method(caps.video.as_obj(), jni::jni_str!("isSizeSupported"), jni::jni_sig!("(II)Z"), &[w.into(), h.into()])?
                    .z(),
            }
        })
        .ok()?;
    if !size_ok {
        log::info!("[support] {}: {need} exceeds the decoder's size / frame-rate range", caps.name);
        return Some(false);
    }
    // Nothing declared: do not guess.
    if need.ten_bit && !caps.profiles.is_empty() && !caps.profiles.iter().any(|p| ten_bit_profiles.contains(p)) {
        log::info!("[support] {}: no 10-bit profile for {need}", caps.name);
        return Some(false);
    }
    Some(true)
}

/// `max-input-size` for a picture of `width`×`height`: ExoPlayer's HEVC rule
/// (4:2:0 at a minimum compression ratio of 2), floored at 1 MiB. Without it
/// the codec picks its own default, and the `video/dolby-vision` decoders on
/// TV SoCs pick small ones: a big 4K I-frame then no longer fits, its tail
/// slices are lost and the decoder conceals them from older pictures —
/// horizontal bands of stale, differently bright image.
fn max_input_size(width: u32, height: u32) -> i32 {
    let pixels = width as usize * height as usize;
    (pixels * 3 / 4).max(1 << 20).min(i32::MAX as usize) as i32
}

/// Warn (once per codec) when a sample is larger than the input buffer and
/// has to be cut — the picture is then corrupted, never silently.
fn warn_truncated(warned: &mut bool, sample: usize, cap: usize, pts_us: i64) {
    if !*warned {
        *warned = true;
        log::warn!(
            "[mc] input sample {} B > input buffer {} B at pts={}ms — truncated, picture corrupt",
            sample,
            cap,
            pts_us / 1000
        );
    }
}

/// Frames the direct codecs reported rendered on the display
/// (`AMediaCodec_setOnFrameRenderedCallback`, API 33+): the frames the
/// viewer actually got, against the ones released. Monotonic across codecs.
static RENDERED_FRAMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Whether a rendered callback is registered on the current codec.
static RENDERED_CALLBACK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Frames reported rendered so far, or `None` without a rendered callback
/// (API < 33, or the codec refused it).
pub fn rendered_frames() -> Option<u64> {
    RENDERED_CALLBACK
        .load(std::sync::atomic::Ordering::Relaxed)
        .then(|| RENDERED_FRAMES.load(std::sync::atomic::Ordering::Relaxed))
}

unsafe extern "C" fn on_frame_rendered(
    _codec: *mut ndk_sys::AMediaCodec,
    _userdata: *mut std::ffi::c_void,
    _media_time_us: i64,
    _system_nano: i64,
) {
    RENDERED_FRAMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Count rendered frames of `codec` (API 33+, resolved at runtime: minSdk is
/// below it). Batched and informational per the API, which is all a
/// per-second rate needs.
unsafe fn register_rendered_callback(codec: *mut ndk_sys::AMediaCodec) {
    type SetFn = unsafe extern "C" fn(
        *mut ndk_sys::AMediaCodec,
        ndk_sys::AMediaCodecOnFrameRendered,
        *mut std::ffi::c_void,
    ) -> ndk_sys::media_status_t;
    static SYM: std::sync::OnceLock<Option<SetFn>> = std::sync::OnceLock::new();
    let f = SYM.get_or_init(|| {
        let name = b"AMediaCodec_setOnFrameRenderedCallback\0";
        let mut sym = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr() as *const _);
        if sym.is_null() {
            let lib = libc::dlopen(b"libmediandk.so\0".as_ptr() as *const _, libc::RTLD_NOW);
            if !lib.is_null() {
                sym = libc::dlsym(lib, name.as_ptr() as *const _);
            }
        }
        if sym.is_null() {
            log::info!("[mc-direct] no AMediaCodec_setOnFrameRenderedCallback (API < 33): rendered frames not counted");
            None
        } else {
            Some(std::mem::transmute::<*mut libc::c_void, SetFn>(sym))
        }
    });
    let ok = f.is_some_and(|set| {
        set(codec, Some(on_frame_rendered), std::ptr::null_mut()) == ndk_sys::media_status_t::AMEDIA_OK
    });
    RENDERED_CALLBACK.store(ok, std::sync::atomic::Ordering::Relaxed);
}

/// The direct codec currently bound to the video plane ([C2]: at most one at
/// a time), so a host Surface swap can move its output without a rebuild.
static LIVE_DIRECT: std::sync::Mutex<Option<std::sync::Weak<SharedDirectCodec>>> =
    std::sync::Mutex::new(None);

/// Move the running direct-mode codec's output to a new video window
/// (`AMediaCodec_setOutputSurface`, API 23+). Called when the host hands over
/// a new video Surface while a pipeline plays — after Home → back the old
/// SurfaceView is destroyed, and a codec left on it renders into an abandoned
/// BufferQueue ("BufferQueue has been abandoned"), so the picture never came
/// back. `window` must stay acquired by the caller for the duration of the
/// call; the codec takes its own reference. See [`Retarget`] for the result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retarget {
    /// No direct codec is playing: the next pipeline build uses the window.
    NoLiveCodec,
    /// The live codec now renders into the new window.
    Moved,
    /// The codec refused the new window (MediaTek Codec2 after its old
    /// Surface was abandoned, -10000): the caller must rebuild.
    Failed,
}

fn live_direct() -> Option<Arc<SharedDirectCodec>> {
    let live = LIVE_DIRECT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|w| w.upgrade())?;
    if live.stopped.load(std::sync::atomic::Ordering::Acquire) {
        return None;
    }
    Some(live)
}

impl SharedDirectCodec {
    /// Point the codec at `w` (caller holds `call_lock`); the codec takes
    /// its own reference and gives up the previous window's.
    unsafe fn switch_output(&self, w: *mut ndk_sys::ANativeWindow) -> ndk_sys::media_status_t {
        self.deferred.lock().unwrap_or_else(|e| e.into_inner()).0 = true;
        let t0 = std::time::Instant::now();
        ndk_sys::ANativeWindow_acquire(w);
        let st = ndk_sys::AMediaCodec_setOutputSurface(self.raw, w);
        let switch_us = t0.elapsed().as_micros();
        if st != ndk_sys::media_status_t::AMEDIA_OK {
            ndk_sys::ANativeWindow_release(w);
        } else {
            let old = self.window.swap(w, std::sync::atomic::Ordering::AcqRel);
            if !old.is_null() {
                ndk_sys::ANativeWindow_release(old);
            }
        }
        // Still under call_lock: release what the render thread handed over,
        // onto whichever surface the codec now has.
        let released = {
            let mut d = self.deferred.lock().unwrap_or_else(|e| e.into_inner());
            d.0 = false;
            std::mem::take(&mut d.1)
        };
        // Every ABR swap switches too (~0.2-0.5 ms); Home takes 2-9 ms.
        let level = if switch_us > 2_000 || !released.is_empty() { log::Level::Info } else { log::Level::Debug };
        log::log!(
            level,
            "[mc-direct] setOutputSurface took {} us; {} frame release(s) handed over meanwhile",
            switch_us,
            released.len()
        );
        if !self.stopped.load(std::sync::atomic::Ordering::Acquire) {
            for (index, present_ns) in released {
                match present_ns {
                    Some(ns) => {
                        ndk_sys::AMediaCodec_releaseOutputBufferAtTime(self.raw, index, ns);
                    }
                    None => {
                        ndk_sys::AMediaCodec_releaseOutputBuffer(self.raw, index, false);
                    }
                }
            }
        }
        st
    }

    /// `call_lock` for a release, or `None` once teardown has begun. At an ABR
    /// swap the old codec's `AMediaCodec_stop` holds the lock for ~5 ms while
    /// the render thread releases that codec's last frames; their buffers die
    /// with the stop, so waiting for it only held the new rung's first frame.
    /// Every other holder keeps the lock for microseconds.
    fn lock_unless_stopping(&self) -> Option<std::sync::MutexGuard<'_, ()>> {
        loop {
            match self.call_lock.try_lock() {
                Ok(guard) => return Some(guard),
                Err(std::sync::TryLockError::Poisoned(p)) => return Some(p.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if self.stopped.load(std::sync::atomic::Ordering::Acquire) {
                        return None;
                    }
                    std::thread::yield_now();
                }
            }
        }
    }

    /// Hand a release to the running surface switch, if there is one.
    /// Returns false when no switch runs (the caller releases itself).
    fn defer_if_switching(&self, index: usize, present_ns: Option<i64>) -> bool {
        let mut d = self.deferred.lock().unwrap_or_else(|e| e.into_inner());
        if d.0 {
            d.1.push((index, present_ns));
        }
        d.0
    }
}

pub fn retarget_direct_output(window: usize) -> Retarget {
    if window == 0 {
        return Retarget::NoLiveCodec;
    }
    let Some(codec) = live_direct() else { return Retarget::NoLiveCodec };
    let _l = codec.call_lock.lock().unwrap_or_else(|e| e.into_inner());
    // The host reports the same window again (a resize, a repeated
    // `surfaceChanged`): nothing to move. Some codecs refuse a switch to the
    // surface they already have, which cost a pipeline rebuild. The codec
    // holds a reference, so the address cannot belong to another window.
    if codec.window.load(std::sync::atomic::Ordering::Acquire) as usize == window {
        return Retarget::Moved;
    }
    let st = unsafe { codec.switch_output(window as *mut ndk_sys::ANativeWindow) };
    if st != ndk_sys::media_status_t::AMEDIA_OK {
        log::warn!("[mc-direct] setOutputSurface -> {:?}; the pipeline must be rebuilt", st);
        return Retarget::Failed;
    }
    // Back on a real window: the placeholder has served its purpose.
    if let Some(reader) = codec.placeholder.lock().unwrap_or_else(|e| e.into_inner()).take() {
        delete_placeholder_off_thread(reader);
    }
    mark_rendered(window);
    log::info!("[mc-direct] output moved to the new video window");
    Retarget::Moved
}

/// Delete a retired placeholder reader on a thread of its own.
///
/// `AImageReader_delete` stops the reader's looper and waits for its thread
/// to exit (`ALooper::stop` -> `requestExitAndWait`). The retarget runs on
/// the host's main thread (`surfaceCreated`), and on a slow box that wait
/// has lasted long enough for an ANR.
fn delete_placeholder_off_thread(reader: ImageReader) {
    // Held only to be dropped on the other thread.
    struct Retired(#[allow(dead_code)] ImageReader);
    // SAFETY: the codec no longer renders into this reader (its output was
    // moved to the host window under call_lock) and nothing else refers to
    // it; an AImageReader may be deleted from any thread.
    unsafe impl Send for Retired {}
    let retired = Retired(reader);
    // If the thread cannot be started, the closure (and the reader) is
    // dropped right here, as before.
    if let Err(e) = std::thread::Builder::new()
        .name("mc-placeholder".into())
        .spawn(move || {
            let t = std::time::Instant::now();
            drop(retired);
            log::info!("[mc-direct] placeholder deleted in {} ms", t.elapsed().as_millis());
        })
    {
        log::warn!("[mc-direct] placeholder delete thread: {e}; deleted inline");
    }
}

/// The host's video Surface is going away: move the live codec onto a
/// private placeholder surface first (ExoPlayer's PlaceholderSurface trick).
/// A codec left on the destroyed Surface renders into an abandoned
/// BufferQueue, and Codec2 on MediaTek then refuses every later
/// setOutputSurface (-10000), which forced a full rebuild (~3 s of black)
/// on every Home -> back. From the placeholder the switch to the new window
/// works. The placeholder drops every frame it gets. Best effort: returns
/// false when there is no live codec or the switch is refused.
pub fn park_direct_output() -> bool {
    let Some(codec) = live_direct() else { return false };
    let parked = codec.park();
    if parked {
        log::info!("[mc-direct] output parked on a placeholder surface");
    }
    parked
}

unsafe impl Send for SharedDirectCodec {}
unsafe impl Sync for SharedDirectCodec {}

impl SharedDirectCodec {
    /// Queue the buffer to the video Surface for display at `present_ns`
    /// (CLOCK_MONOTONIC). `present_ns <= now` displays ASAP.
    fn release_at(&self, index: usize, present_ns: i64) {
        if self.stopped.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        if self.defer_if_switching(index, Some(present_ns)) {
            return;
        }
        let Some(_l) = self.lock_unless_stopping() else { return };
        let st = unsafe {
            ndk_sys::AMediaCodec_releaseOutputBufferAtTime(self.raw, index, present_ns)
        };
        if st != ndk_sys::media_status_t::AMEDIA_OK {
            log::trace!("[mc-direct] releaseAtTime({}) -> {:?}", index, st);
        }
    }

    /// Return the buffer to the codec without rendering (dropped frame).
    fn release_drop(&self, index: usize) {
        if self.stopped.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        if self.defer_if_switching(index, None) {
            return;
        }
        let Some(_l) = self.lock_unless_stopping() else { return };
        let _ = unsafe { ndk_sys::AMediaCodec_releaseOutputBuffer(self.raw, index, false) };
    }

    /// Move the output onto a private placeholder surface that recycles
    /// every buffer at once. True when the codec renders into one now
    /// (already, or after this call); false when it could not be moved and
    /// stays where it was.
    fn park(&self) -> bool {
        // Not held across call_lock: retarget_direct_output takes the two
        // the other way round.
        if self.placeholder.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            return true;
        }
        let (w, h) = self.size;
        let reader = ImageReader::new_with_usage(
            w.max(2),
            h.max(2),
            ImageFormat::PRIVATE,
            HardwareBufferUsage::GPU_SAMPLED_IMAGE,
            // One image: OMX (ACodec) refuses a surface that holds more
            // buffers than the screen it planned for ("new surface holds onto
            // more buffers (5) than planned for (4)" with 4 images). The
            // listener hands each image back at once anyway.
            1,
        );
        let mut reader = match reader {
            Ok(r) => r,
            Err(e) => {
                log::warn!("[mc-direct] placeholder surface: {:?}", e);
                return false;
            }
        };
        // Recycle every buffer at once so the codec never waits on the consumer.
        let _ = reader.set_image_listener(Box::new(|r: &ImageReader| {
            while let Ok(AcquireResult::Image(img)) = r.acquire_next_image() {
                drop(img);
            }
        }));
        let window = match reader.window() {
            Ok(win) => win,
            Err(e) => {
                log::warn!("[mc-direct] placeholder window: {:?}", e);
                return false;
            }
        };
        let _l = self.call_lock.lock().unwrap_or_else(|e| e.into_inner());
        let st = unsafe { self.switch_output(window.ptr().as_ptr()) };
        if st != ndk_sys::media_status_t::AMEDIA_OK {
            log::warn!("[mc-direct] setOutputSurface(placeholder) -> {:?}", st);
            return false;
        }
        // Still under call_lock, so a retarget cannot run in between.
        *self.placeholder.lock().unwrap_or_else(|e| e.into_inner()) = Some(reader);
        true
    }

    /// Teardown: park the output, invalidate all outstanding release
    /// handles, then stop.
    ///
    /// Stopped while frames of it still sit on the display, an OMX codec
    /// waits for those buffers to come back. ExoPlayer drains a codec to
    /// end of stream before releasing it for the same reason. The
    /// placeholder hands every buffer back at once. Best effort: a codec that refuses
    /// the move is stopped where it is, as before.
    fn stop(&self) {
        let t0 = std::time::Instant::now();
        let parked = self.park();
        let park_us = t0.elapsed().as_micros() as u64;
        self.stopped.store(true, std::sync::atomic::Ordering::Release);
        let _l = self.call_lock.lock().unwrap();
        let t1 = std::time::Instant::now();
        unsafe {
            ndk_sys::AMediaCodec_stop(self.raw);
        }
        let stop_us = t1.elapsed().as_micros() as u64;
        *self.teardown.lock().unwrap_or_else(|e| e.into_inner()) = Some(Teardown { parked, park_us, stop_us });
    }
}

/// How a direct codec went away: whether its output was parked first, and
/// what parking and `AMediaCodec_stop` took.
#[derive(Clone, Copy, Debug)]
struct Teardown {
    parked: bool,
    park_us: u64,
    stop_us: u64,
}

/// The last finished teardown and its `AMediaCodec_delete` time (µs). The
/// next codec's error context reports it, so field reports show whether the
/// previous decoder was released promptly.
static LAST_TEARDOWN: std::sync::Mutex<Option<(Teardown, u64)>> = std::sync::Mutex::new(None);

/// Video windows a direct codec has rendered into. An OMX codec configured
/// on one of them again gets a black frame there first (see
/// [`super::window_clear`]).
static RENDERED_WINDOWS: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

/// A direct codec renders into `window` now (configured there, or moved
/// there after Home).
fn mark_rendered(window: usize) {
    let mut w = RENDERED_WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
    if !w.contains(&window) {
        // A few windows per session; keep the list short anyway.
        if w.len() >= 8 {
            w.remove(0);
        }
        w.push(window);
    }
}

impl Drop for SharedDirectCodec {
    fn drop(&mut self) {
        // Last reference (decoder + every in-flight frame) gone.
        let t0 = std::time::Instant::now();
        unsafe {
            ndk_sys::AMediaCodec_delete(self.raw);
            OPEN_DIRECT_CODECS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            LAST_DIRECT_DELETE_MS.store(uptime_ms(), std::sync::atomic::Ordering::Release);
            let w = self.window.load(std::sync::atomic::Ordering::Acquire);
            if !w.is_null() {
                ndk_sys::ANativeWindow_release(w);
            }
        }
        // [C2] The Surface producer connection is now released (delete is
        // synchronous) — let the next direct codec configure onto it.
        DIRECT_WINDOW_BUSY.store(false, std::sync::atomic::Ordering::Release);
        let delete_us = t0.elapsed().as_micros() as u64;
        if let Some(t) = *self.teardown.lock().unwrap_or_else(|e| e.into_inner()) {
            log::info!(
                "[mc-direct] codec released: parked={} park {} us, stop {} us, delete {} us",
                t.parked,
                t.park_us,
                t.stop_us,
                delete_us
            );
            *LAST_TEARDOWN.lock().unwrap_or_else(|e| e.into_inner()) = Some((t, delete_us));
        }
    }
}

/// A decoded frame living inside the codec: the renderer releases it to
/// the video Surface with a presentation timestamp; dropping it unrendered
/// hands the buffer back to the codec (LATE drains, teardown).
pub struct DirectVideoFrame {
    codec: Arc<SharedDirectCodec>,
    index: usize,
    released: std::sync::atomic::AtomicBool,
}

impl DirectVideoFrame {
    /// Queue for display at `present_ns` (CLOCK_MONOTONIC nanoseconds;
    /// values in the past display at the next vsync).
    pub fn render_at(&self, present_ns: i64) {
        if !self.released.swap(true, std::sync::atomic::Ordering::AcqRel) {
            self.codec.output_held.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            self.codec.release_at(self.index, present_ns);
        }
    }

    /// How long the codec has been refusing input, ms (0 = it takes input).
    pub fn decoder_input_blocked_ms(&self) -> u64 {
        match self.codec.input_blocked_since_ms.load(std::sync::atomic::Ordering::Relaxed) {
            0 => 0,
            since => uptime_ms().saturating_sub(since),
        }
    }
}

impl Drop for DirectVideoFrame {
    fn drop(&mut self) {
        if !self.released.swap(true, std::sync::atomic::Ordering::AcqRel) {
            self.codec.output_held.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            self.codec.release_drop(self.index);
        }
    }
}

// MediaCodec/ImageReader wrap NonNull pointers and aren't auto-Send.
// Single-threaded ownership inside the decoder task is fine.
unsafe impl Send for MediaCodecDecoder {}

impl MediaCodecDecoder {
    /// The shared direct codec was stopped (teardown in progress).
    fn stop_requested_codec(&self) -> bool {
        self.direct
            .as_ref()
            .is_some_and(|d| d.stopped.load(std::sync::atomic::Ordering::Acquire))
    }

    /// The pipeline asked this decoder's task to stop (seek, switch, teardown).
    fn stop_requested(&self) -> bool {
        self.stop_signal
            .as_ref()
            .is_some_and(|s| s.load(std::sync::atomic::Ordering::Relaxed))
    }

    pub fn new() -> Self {
        Self {
            reader: None,
            codec: None,
            direct: None,
            direct_window: 0,
            width: 0,
            height: 0,
            last_decoded_pts_us: -1,
            decoded_frame_idx: 0,
            color: Default::default(),
            pending_hdr_meta: Default::default(),
            static_hdr_meta: None,
            seen_max_cll_nits: None,
            keep_dv_nalus: false,
            stop_signal: None,
            direct_mime: "",
            adaptive: false,
            max_size: (0, 0),
            dovi_profile: None,
            pending_csd: None,
            truncation_warned: false,
            codec_label: String::new(),
            configured_size: (0, 0),
            surface_wait_ms: 0,
            surface_forced: false,
            window_clear: None,
            max_instances: None,
            prev_codec_wait_ms: 0,
            retried_alone: false,
            decoder_hint: String::new(),
            created_ms: 0,
            slow_release_wait_ms: 0,
            input_slot: None,
            input_wait: None,
        }
    }

    /// Name of a created codec (`AMediaCodec_getName`, API 28; looked up at
    /// runtime because the app supports API 26). None below 28 or on error.
    fn codec_name(codec: *mut ndk_sys::AMediaCodec) -> Option<String> {
        type GetName = unsafe extern "C" fn(*mut ndk_sys::AMediaCodec, *mut *mut std::ffi::c_char) -> i32;
        type ReleaseName = unsafe extern "C" fn(*mut ndk_sys::AMediaCodec, *mut std::ffi::c_char);
        unsafe {
            let lib = libc::dlopen(c"libmediandk.so".as_ptr(), libc::RTLD_NOW | libc::RTLD_NOLOAD);
            let lib = if lib.is_null() { libc::dlopen(c"libmediandk.so".as_ptr(), libc::RTLD_NOW) } else { lib };
            if lib.is_null() {
                return None;
            }
            let get = libc::dlsym(lib, c"AMediaCodec_getName".as_ptr());
            let release = libc::dlsym(lib, c"AMediaCodec_releaseName".as_ptr());
            if get.is_null() || release.is_null() {
                return None;
            }
            let get: GetName = std::mem::transmute(get);
            let release: ReleaseName = std::mem::transmute(release);
            let mut out: *mut std::ffi::c_char = std::ptr::null_mut();
            if get(codec, &mut out) != 0 || out.is_null() {
                return None;
            }
            let name = std::ffi::CStr::from_ptr(out).to_string_lossy().into_owned();
            release(codec, out);
            Some(name)
        }
    }

    /// A direct configure/start just failed. If it asked for ABR headroom,
    /// remember to ask for the picture size only from now on (see
    /// [`ADAPTIVE_HEADROOM_REFUSED`]); returns a note for the error text.
    fn refuse_headroom(&self, width: u32, height: u32) -> String {
        if self.max_size == (width, height) {
            return String::new();
        }
        if !ADAPTIVE_HEADROOM_REFUSED.swap(true, std::sync::atomic::Ordering::AcqRel) {
            log::warn!(
                "[mc-direct] configured for {}x{} headroom and failed; asking for the picture size only from now on",
                self.max_size.0, self.max_size.1
            );
        }
        format!(" (asked for {}x{} headroom; next try without)", self.max_size.0, self.max_size.1)
    }

    /// Whether codec `name` supports `adaptive-playback` for `mime`, and
    /// whether it accepts pictures of `max` (MediaCodecInfo, via JNI).
    /// `(false, false)` on any JNI trouble.
    fn adaptive_support(name: &str, mime: &str, max: (u32, u32)) -> (bool, bool) {
        let ctx = ndk_context::android_context();
        let vm = unsafe { jni::JavaVM::from_raw(ctx.vm().cast()) };
        vm.attach_current_thread(|env| -> Result<(bool, bool), jni::errors::Error> {
            let list = env.new_object(
                jni::jni_str!("android/media/MediaCodecList"),
                jni::jni_sig!("(I)V"),
                &[1i32.into()],
            )?;
            let infos = env
                .call_method(
                    &list,
                    jni::jni_str!("getCodecInfos"),
                    jni::jni_sig!("()[Landroid/media/MediaCodecInfo;"),
                    &[],
                )?
                .l()?;
            let infos = env.cast_local::<jni::objects::JObjectArray>(infos)?;
            let n = infos.len(env)?;
            for i in 0..n {
                let info = infos.get_element(env, i)?;
                let jname = env
                    .call_method(&info, jni::jni_str!("getName"), jni::jni_sig!("()Ljava/lang/String;"), &[])?
                    .l()?;
                let jname = env.cast_local::<jni::objects::JString>(jname)?;
                if jname.try_to_string(env)? != name {
                    continue;
                }
                let jmime = env.new_string(mime)?;
                let caps = env
                    .call_method(
                        &info,
                        jni::jni_str!("getCapabilitiesForType"),
                        jni::jni_sig!("(Ljava/lang/String;)Landroid/media/MediaCodecInfo$CodecCapabilities;"),
                        &[(&jmime).into()],
                    )?
                    .l()?;
                let feature = env.new_string("adaptive-playback")?;
                let adaptive = env
                    .call_method(
                        &caps,
                        jni::jni_str!("isFeatureSupported"),
                        jni::jni_sig!("(Ljava/lang/String;)Z"),
                        &[(&feature).into()],
                    )?
                    .z()?;
                let vcaps = env
                    .call_method(
                        &caps,
                        jni::jni_str!("getVideoCapabilities"),
                        jni::jni_sig!("()Landroid/media/MediaCodecInfo$VideoCapabilities;"),
                        &[],
                    )?
                    .l()?;
                let size_ok = !vcaps.is_null()
                    && env
                        .call_method(
                            &vcaps,
                            jni::jni_str!("isSizeSupported"),
                            jni::jni_sig!("(II)Z"),
                            &[(max.0 as i32).into(), (max.1 as i32).into()],
                        )?
                        .z()?;
                return Ok((adaptive, size_ok));
            }
            Ok((false, false))
        })
        .unwrap_or((false, false))
    }

    /// Resolve the platform decoder NAME for (mime, profile) via the Java
    /// `MediaCodecList.findDecoderForFormat` — the NDK has no codec
    /// enumeration, and `createDecoderByType` just takes the FIRST decoder
    /// registered for the mime (on MTK that picks the AVC-based
    /// `dvav.ser` for video/dolby-vision even for HEVC profiles). Returns
    /// None on any JNI trouble; caller falls back to createDecoderByType.
    fn find_decoder_name(mime: &str, profile: i32, width: i32, height: i32) -> Option<String> {
        let ctx = ndk_context::android_context();
        let vm = unsafe { jni::JavaVM::from_raw(ctx.vm().cast()) };
        // jni 0.22 dropped the AttachGuard-returning attach in favour of a
        // scoped callback handed a `&mut Env`. All the calls below return
        // jni::errors::Error, so we `?` inside and collapse the
        // Result<Option<_>> back to an Option for the caller (any JNI trouble
        // → None → caller falls back to createDecoderByType).
        // jni 0.22 also requires class/method names and signatures to be
        // null-terminated JNIStr/MethodSignature (built at compile time by the
        // jni_str!/jni_sig! macros) instead of plain &str, and JObject ->
        // JString goes through env.cast_local rather than a From impl.
        vm.attach_current_thread(|env| -> Result<Option<String>, jni::errors::Error> {
            let jmime = env.new_string(mime)?;
            let fmt = env
                .call_static_method(
                    jni::jni_str!("android/media/MediaFormat"),
                    jni::jni_str!("createVideoFormat"),
                    jni::jni_sig!("(Ljava/lang/String;II)Landroid/media/MediaFormat;"),
                    &[(&jmime).into(), width.into(), height.into()],
                )?
                .l()?;
            let kprofile = env.new_string("profile")?;
            env.call_method(
                &fmt,
                jni::jni_str!("setInteger"),
                jni::jni_sig!("(Ljava/lang/String;I)V"),
                &[(&kprofile).into(), profile.into()],
            )?;

            // MediaCodecList(MediaCodecList.ALL_CODECS = 1)
            let list = env.new_object(
                jni::jni_str!("android/media/MediaCodecList"),
                jni::jni_sig!("(I)V"),
                &[1i32.into()],
            )?;
            let name = env
                .call_method(
                    &list,
                    jni::jni_str!("findDecoderForFormat"),
                    jni::jni_sig!("(Landroid/media/MediaFormat;)Ljava/lang/String;"),
                    &[(&fmt).into()],
                )?
                .l()?;
            if name.is_null() {
                return Ok(None);
            }
            let jstr = env.cast_local::<jni::objects::JString>(name)?;
            let s = jstr.try_to_string(env)?;
            Ok(Some(s))
        })
        .ok()
        .flatten()
    }

    /// `maxSupportedInstances` of the first hardware decoder registered for
    /// `mime` (the one `createDecoderByType` picks), cached per mime. `None`
    /// on JNI trouble or when no such decoder is listed.
    fn max_instances(mime: &str) -> Option<(String, i32)> {
        if let Some((_, n)) = MAX_INSTANCES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(m, _)| m == mime)
        {
            return n.clone();
        }
        let ctx = ndk_context::android_context();
        let vm = unsafe { jni::JavaVM::from_raw(ctx.vm().cast()) };
        let n = vm
            .attach_current_thread(|env| -> Result<Option<(String, i32)>, jni::errors::Error> {
                // MediaCodecList(MediaCodecList.REGULAR_CODECS = 0)
                let list = env.new_object(
                    jni::jni_str!("android/media/MediaCodecList"),
                    jni::jni_sig!("(I)V"),
                    &[0i32.into()],
                )?;
                let infos = env
                    .call_method(
                        &list,
                        jni::jni_str!("getCodecInfos"),
                        jni::jni_sig!("()[Landroid/media/MediaCodecInfo;"),
                        &[],
                    )?
                    .l()?;
                let infos = env.cast_local::<jni::objects::JObjectArray>(infos)?;
                let len = infos.len(env)?;
                for i in 0..len {
                    let info = infos.get_element(env, i)?;
                    if env.call_method(&info, jni::jni_str!("isEncoder"), jni::jni_sig!("()Z"), &[])?.z()? {
                        continue;
                    }
                    let jname = env
                        .call_method(&info, jni::jni_str!("getName"), jni::jni_sig!("()Ljava/lang/String;"), &[])?
                        .l()?;
                    let name = env.cast_local::<jni::objects::JString>(jname)?.try_to_string(env)?;
                    // Software decoders never hold the scarce hardware slot.
                    let lower = name.to_ascii_lowercase();
                    if lower.starts_with("omx.google.") || lower.starts_with("c2.android.") || lower.contains(".sw.") {
                        continue;
                    }
                    let types = env
                        .call_method(
                            &info,
                            jni::jni_str!("getSupportedTypes"),
                            jni::jni_sig!("()[Ljava/lang/String;"),
                            &[],
                        )?
                        .l()?;
                    let types = env.cast_local::<jni::objects::JObjectArray>(types)?;
                    let tn = types.len(env)?;
                    let mut matches = false;
                    for t in 0..tn {
                        let jt = types.get_element(env, t)?;
                        let ty = env.cast_local::<jni::objects::JString>(jt)?.try_to_string(env)?;
                        if ty.eq_ignore_ascii_case(mime) {
                            matches = true;
                            break;
                        }
                    }
                    if !matches {
                        continue;
                    }
                    let jmime = env.new_string(mime)?;
                    let caps = env
                        .call_method(
                            &info,
                            jni::jni_str!("getCapabilitiesForType"),
                            jni::jni_sig!("(Ljava/lang/String;)Landroid/media/MediaCodecInfo$CodecCapabilities;"),
                            &[(&jmime).into()],
                        )?
                        .l()?;
                    let max = env
                        .call_method(&caps, jni::jni_str!("getMaxSupportedInstances"), jni::jni_sig!("()I"), &[])?
                        .i()?;
                    log::info!("MediaCodecDecoder: {} for {} reports max {} instance(s)", name, mime, max);
                    return Ok(Some((name, max)));
                }
                Ok(None)
            })
            .ok()
            .flatten();
        MAX_INSTANCES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((mime.to_string(), n.clone()));
        n
    }

    /// This device gives decoder cores back late (see [`SLOW_RELEASE_LEARNED`]).
    fn slow_release(&self) -> bool {
        SLOW_RELEASE_LEARNED.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Hold off (bounded by the cooldown, abortable by the stop signal) until
    /// [`SLOW_RELEASE_COOLDOWN_MS`] have passed since the last direct delete.
    /// Returns the ms waited.
    fn wait_for_slow_release(&self) -> u32 {
        use std::sync::atomic::Ordering;
        let last = LAST_DIRECT_DELETE_MS.load(Ordering::Acquire);
        if last == 0 {
            return 0;
        }
        let mut waited = 0u32;
        while uptime_ms().saturating_sub(last) < SLOW_RELEASE_COOLDOWN_MS && !self.stop_requested() {
            std::thread::sleep(Duration::from_millis(20));
            waited += 20;
        }
        if waited > 0 {
            log::info!("[mc-direct] slow-release device: waited {}ms after the last codec delete", waited);
        }
        waited
    }

    /// A direct-codec error. A fresh codec that fails before its first frame
    /// soon after a previous delete marks the device as slow-release, so the
    /// supervisor's retry (and every codec after it) waits for the vendor
    /// service to let the core go.
    fn direct_failure(&self, e: String) -> DecoderError {
        use std::sync::atomic::Ordering;
        let last = LAST_DIRECT_DELETE_MS.load(Ordering::Acquire);
        if self.decoded_frame_idx == 0
            && last != 0
            && self.created_ms != 0
            && self.created_ms.saturating_sub(last) < SLOW_RELEASE_SUSPECT_MS
            && !self.stop_requested()
            && !SLOW_RELEASE_LEARNED.swap(true, Ordering::AcqRel)
        {
            log::warn!(
                "[mc-direct] {} failed before its first frame {}ms after a codec delete ({}); slow release from now on",
                self.codec_label,
                self.created_ms.saturating_sub(last),
                e
            );
        }
        e.into()
    }

    /// Wait (bounded, abortable by the stop signal) until no other direct
    /// codec of this process is alive. Returns the ms waited.
    fn wait_for_previous_codecs(&self) -> u32 {
        use std::sync::atomic::Ordering;
        let mut waited = 0u32;
        while OPEN_DIRECT_CODECS.load(Ordering::Acquire) > 0
            && waited < PREV_CODEC_WAIT_MS
            && !self.stop_requested()
        {
            std::thread::sleep(Duration::from_millis(5));
            waited += 5;
        }
        let left = OPEN_DIRECT_CODECS.load(Ordering::Acquire);
        if left > 0 {
            log::warn!(
                "[mc-direct] {} previous codec(s) still alive after {}ms; configuring beside them",
                left,
                waited
            );
        } else {
            log::info!("[mc-direct] previous codec gone after {}ms", waited);
        }
        waited
    }

    /// Direct-mode configure: raw FFI codec attached to the video Surface.
    ///
    /// A format switch the old codec cannot take in place (another codec,
    /// bit depth, HDR transfer, a bigger picture) builds a new codec while
    /// the old one is stopped but not yet deleted: its last frames are still
    /// queued, and `AMediaCodec_delete` waits for them. A stopped codec still
    /// holds its hardware instance, so on a SoC with a single (4K) decoder
    /// instance the new one fails to create or configure (the Realtek
    /// pattern of Jellyfin Android TV #5908).
    ///
    /// - Decoder with room for more instances: no waiting, the switch stays
    ///   as fast as it was.
    /// - Single instance (or learned so, below): wait until the previous
    ///   codec is deleted, then create.
    /// - A first attempt that fails while a previous codec is alive marks
    ///   the device as single-instance for the rest of the process, waits,
    ///   and tries once more here rather than failing the whole pipeline.
    fn configure_direct(&mut self, params: &VideoDecoderParams, mime: &str) -> Result<(), DecoderError> {
        use std::sync::atomic::Ordering;
        let found = Self::max_instances(mime);
        self.decoder_hint = found.as_ref().map(|(n, _)| n.clone()).unwrap_or_default();
        self.max_instances = found.map(|(_, m)| m);
        self.prev_codec_wait_ms = 0;
        self.retried_alone = false;
        self.slow_release_wait_ms = 0;
        self.created_ms = 0;
        let exclusive =
            EXCLUSIVE_LEARNED.load(Ordering::Acquire) || self.max_instances.is_some_and(|n| n <= 1);
        // A slow-release device needs the previous codec deleted too, before
        // its cooldown can even start.
        if (exclusive || self.slow_release()) && OPEN_DIRECT_CODECS.load(Ordering::Acquire) > 0 {
            self.prev_codec_wait_ms = self.wait_for_previous_codecs();
        }
        if self.slow_release() {
            self.slow_release_wait_ms = self.wait_for_slow_release();
        }
        match self.configure_direct_once(params, mime) {
            Ok(()) => Ok(()),
            // Our own failed codec is deleted again by now, so this counts
            // only the previous ones.
            // Not for Dolby Vision: its failure is usually a profile the
            // device lacks, and the caller falls back to HEVC, which then
            // gets this retry.
            Err(first)
                if mime != "video/dolby-vision"
                    && OPEN_DIRECT_CODECS.load(Ordering::Acquire) > 0
                    && !self.stop_requested() =>
            {
                if !EXCLUSIVE_LEARNED.swap(true, Ordering::AcqRel) {
                    log::warn!(
                        "[mc-direct] {} failed beside a previous codec ({}); safe handoff from now on",
                        mime,
                        first
                    );
                }
                self.prev_codec_wait_ms += self.wait_for_previous_codecs();
                if self.slow_release() {
                    self.slow_release_wait_ms += self.wait_for_slow_release();
                }
                self.retried_alone = true;
                self.configure_direct_once(params, mime).map_err(|e| -> DecoderError {
                    format!("{e} (first attempt, beside a previous codec: {first})").into()
                })
            }
            Err(e) => Err(e),
        }
    }

    /// One attempt of [`configure_direct`](Self::configure_direct). On error
    /// nothing it created is left alive.
    fn configure_direct_once(&mut self, params: &VideoDecoderParams, mime: &str) -> Result<(), DecoderError> {
        use std::ffi::CString;
        unsafe {
            let mime_c = CString::new(mime).unwrap();
            // Profile-aware decoder resolution (Java MediaCodecList) with
            // createDecoderByType as the fallback. Essential for DV, where
            // several profile-specific decoders register the same mime.
            let profile_const: i32 = match params.dovi_profile {
                Some(4) => 0x10,
                Some(5) => 0x20,
                Some(6) => 0x40,
                Some(7) => 0x80,
                Some(8) => 0x100,
                Some(9) => 0x200,
                _ => 0,
            };
            let resolved = if mime == "video/dolby-vision" && profile_const != 0 {
                Self::find_decoder_name(
                    mime,
                    profile_const,
                    params.width as i32,
                    params.height as i32,
                )
            } else {
                None
            };
            let codec = match &resolved {
                Some(name) => {
                    log::info!("MediaCodecDecoder: resolved decoder {} for {} profile {:?}",
                        name, mime, params.dovi_profile);
                    let name_c = CString::new(name.as_str()).unwrap();
                    ndk_sys::AMediaCodec_createCodecByName(name_c.as_ptr())
                }
                None => ndk_sys::AMediaCodec_createDecoderByType(mime_c.as_ptr()),
            };
            if codec.is_null() {
                return Err(format!(
                    "decoder creation failed (mime {}, resolved {:?})",
                    mime, resolved
                )
                .into());
            }
            OPEN_DIRECT_CODECS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            self.created_ms = uptime_ms();
            self.codec_label = Self::codec_name(codec).unwrap_or_else(|| mime.to_string());

            // In-place ABR switches: configure for the ladder's largest
            // picture where the codec can change resolution in place
            // (adaptive playback), so a switch keeps this codec.
            let want_max = if ADAPTIVE_HEADROOM_REFUSED.load(std::sync::atomic::Ordering::Acquire) {
                (params.width, params.height)
            } else {
                (params.max_width.max(params.width), params.max_height.max(params.height))
            };
            let (adaptive, max_ok) = match Self::codec_name(codec) {
                Some(name) => {
                    let (a, ok) = Self::adaptive_support(&name, mime, want_max);
                    log::info!(
                        "MediaCodecDecoder: {} adaptive-playback={} {}x{} supported={}",
                        name, a, want_max.0, want_max.1, ok
                    );
                    (a, ok)
                }
                None => (false, false),
            };
            self.adaptive = adaptive;
            self.max_size = if adaptive && max_ok {
                want_max
            } else {
                (params.width, params.height)
            };

            let format = ndk_sys::AMediaFormat_new();
            let key_mime = CString::new("mime").unwrap();
            ndk_sys::AMediaFormat_setString(format, key_mime.as_ptr(), mime_c.as_ptr());
            let key_w = CString::new("width").unwrap();
            let key_h = CString::new("height").unwrap();
            ndk_sys::AMediaFormat_setInt32(format, key_w.as_ptr(), params.width as i32);
            ndk_sys::AMediaFormat_setInt32(format, key_h.as_ptr(), params.height as i32);
            if self.adaptive && self.max_size != (params.width, params.height) {
                ndk_sys::AMediaFormat_setInt32(format, c"max-width".as_ptr(), self.max_size.0 as i32);
                ndk_sys::AMediaFormat_setInt32(format, c"max-height".as_ptr(), self.max_size.1 as i32);
            }
            ndk_sys::AMediaFormat_setInt32(
                format,
                c"max-input-size".as_ptr(),
                max_input_size(self.max_size.0, self.max_size.1),
            );
            let fps_milli = CONTENT_FPS_MILLI.load(std::sync::atomic::Ordering::Acquire);
            if fps_milli > 0 {
                ndk_sys::AMediaFormat_setFloat(format, c"frame-rate".as_ptr(), fps_milli as f32 / 1000.0);
            }
            self.truncation_warned = false;
            if mime == "video/dolby-vision" {
                // MediaCodecInfo.CodecProfileLevel DolbyVisionProfile*
                // constants — DV decoders key their mode off this.
                let profile_const: i32 = match params.dovi_profile {
                    Some(4) => 0x10,  // DvheDtr
                    Some(5) => 0x20,  // DvheStn
                    Some(6) => 0x40,  // DvheDth
                    Some(7) => 0x80,  // DvheDtb
                    Some(8) => 0x100, // DvheSt
                    Some(9) => 0x200, // DvavSe
                    _ => 0x100,
                };
                let key_profile = CString::new("profile").unwrap();
                ndk_sys::AMediaFormat_setInt32(format, key_profile.as_ptr(), profile_const);
            }
            if !params.hvcc_nalus.is_empty() {
                let mut csd = Vec::new();
                for n in &params.hvcc_nalus {
                    csd.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                    csd.extend_from_slice(n);
                }
                let key_csd = CString::new("csd-0").unwrap();
                ndk_sys::AMediaFormat_setBuffer(
                    format,
                    key_csd.as_ptr(),
                    csd.as_ptr() as *const _,
                    csd.len(),
                );
            }

            // [C2] Claim the shared Surface before connecting our producer to
            // it (AMediaCodec_configure binds the codec to the window). Wait
            // for any prior direct codec to finish its AMediaCodec_delete
            // (which clears the flag in Drop) so we never configure into a
            // half-released Surface. Bounded — a leaked frame ref can't wedge
            // configure forever; the produced=0 watchdog then recovers.
            {
                use std::sync::atomic::Ordering;
                let mut waited = 0u32;
                while DIRECT_WINDOW_BUSY
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    if waited >= 500 {
                        log::warn!(
                            "[mc-direct] prior codec still owns the Surface after ~1s; configuring anyway"
                        );
                        DIRECT_WINDOW_BUSY.store(true, Ordering::Release);
                        self.surface_forced = true;
                        break;
                    }
                    waited += 1;
                    std::thread::sleep(Duration::from_millis(2));
                }
                self.surface_wait_ms = waited * 2;
            }

            // An OMX vendor pipeline (Realtek) keeps the window's layer bound
            // to the decoder whose frame it still shows, and a new decoder
            // there never starts. Replace that frame with a plain one first.
            // Codec2 decoders take a used window fine; they skip this.
            self.window_clear = None;
            let used = RENDERED_WINDOWS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&self.direct_window);
            if used && self.codec_label.starts_with("OMX.") {
                let t0 = std::time::Instant::now();
                let r = super::window_clear::clear_window(self.direct_window as *mut ndk_sys::ANativeWindow);
                let us = t0.elapsed().as_micros() as u64;
                match &r {
                    Ok(()) => log::info!("[mc-direct] black frame on the used video window ({} us)", us),
                    Err(e) => log::warn!("[mc-direct] black frame on the used video window failed: {}", e),
                }
                self.window_clear = Some(r.map(|()| us));
            }

            let st = ndk_sys::AMediaCodec_configure(
                codec,
                format,
                self.direct_window as *mut ndk_sys::ANativeWindow,
                std::ptr::null_mut(),
                0,
            );
            ndk_sys::AMediaFormat_delete(format);
            if st != ndk_sys::media_status_t::AMEDIA_OK {
                ndk_sys::AMediaCodec_delete(codec);
                OPEN_DIRECT_CODECS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                LAST_DIRECT_DELETE_MS.store(uptime_ms(), std::sync::atomic::Ordering::Release);
                // No SharedDirectCodec will be created to release the gate.
                DIRECT_WINDOW_BUSY.store(false, std::sync::atomic::Ordering::Release);
                return Err(format!(
                    "AMediaCodec_configure(direct): {:?}{}",
                    st,
                    self.refuse_headroom(params.width, params.height)
                )
                .into());
            }
            let st = ndk_sys::AMediaCodec_start(codec);
            if st != ndk_sys::media_status_t::AMEDIA_OK {
                ndk_sys::AMediaCodec_delete(codec);
                OPEN_DIRECT_CODECS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                LAST_DIRECT_DELETE_MS.store(uptime_ms(), std::sync::atomic::Ordering::Release);
                DIRECT_WINDOW_BUSY.store(false, std::sync::atomic::Ordering::Release);
                return Err(format!(
                    "AMediaCodec_start(direct): {:?}{}",
                    st,
                    self.refuse_headroom(params.width, params.height)
                )
                .into());
            }

            mark_rendered(self.direct_window);
            let window = self.direct_window as *mut ndk_sys::ANativeWindow;
            ndk_sys::ANativeWindow_acquire(window);
            self.direct = Some(Arc::new(SharedDirectCodec {
                raw: codec,
                call_lock: std::sync::Mutex::new(()),
                stopped: std::sync::atomic::AtomicBool::new(false),
                window: std::sync::atomic::AtomicPtr::new(window),
                size: (params.width as i32, params.height as i32),
                placeholder: std::sync::Mutex::new(None),
                deferred: std::sync::Mutex::new((false, Vec::new())),
                input_blocked_since_ms: std::sync::atomic::AtomicU64::new(0),
                output_held: std::sync::atomic::AtomicU32::new(0),
                teardown: std::sync::Mutex::new(None),
            }));
            register_rendered_callback(codec);
            if let Some(d) = &self.direct {
                *LIVE_DIRECT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(d));
            }
        }
        self.direct_mime = if mime == "video/dolby-vision" { "video/dolby-vision" } else { "video/hevc" };
        self.dovi_profile = params.dovi_profile;
        log::info!(
            "MediaCodecDecoder: configured {} DIRECT to video surface, {}x{} (max {}x{}, frame-rate {:.3})",
            mime,
            params.width,
            params.height,
            self.max_size.0,
            self.max_size.1,
            CONTENT_FPS_MILLI.load(std::sync::atomic::Ordering::Acquire) as f32 / 1000.0
        );
        Ok(())
    }

    /// Take a free input buffer from the direct codec into `input_slot`, without
    /// waiting. `Ok(false)` = none free. An error once the codec has refused
    /// input for too long with nothing coming out of it either, so the
    /// supervisor rebuilds it instead of the picture standing still forever.
    fn poll_input_slot(&mut self) -> Result<bool, DecoderError> {
        use std::sync::atomic::Ordering;
        if self.input_slot.is_some() {
            return Ok(true);
        }
        let direct = Arc::clone(self.direct.as_ref().unwrap());
        // Poll with no timeout: a blocking dequeue would hold `call_lock`, and
        // the render thread's releaseOutputBufferAtTime needs the same lock
        // (presenting a frame waited up to 28 ms on the Streamer).
        let idx = {
            let _l = direct.call_lock.lock().unwrap();
            unsafe { ndk_sys::AMediaCodec_dequeueInputBuffer(direct.raw, 0) }
        };
        if idx >= 0 {
            direct.input_blocked_since_ms.store(0, Ordering::Relaxed);
            self.input_wait = None;
            self.input_slot = Some(idx as usize);
            return Ok(true);
        }
        if idx != -1 {
            // Anything but AMEDIACODEC_INFO_TRY_AGAIN_LATER (-1).
            return Err(self.direct_failure(format!("dequeueInputBuffer(direct): {}", idx)));
        }
        let _ = direct.input_blocked_since_ms.compare_exchange(
            0,
            uptime_ms(),
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
        let now = std::time::Instant::now();
        let wait = self.input_wait.get_or_insert_with(|| super::input_wait::InputWait::new(now));
        // Which side is stuck: buffers held by the app (queued or waiting to
        // be shown) versus a codec that has them all and does nothing.
        let held = direct.output_held.load(Ordering::Relaxed);
        let waited_ms = wait.poll(now, held);
        let produced = self.decoded_frame_idx;
        // Never any output since configure: a codec that lost the race for the
        // Surface. Shorter, nothing was on screen yet.
        if produced == 0 && waited_ms >= 2_000 {
            return Err(format!(
                "submit_direct: codec produced no output {}ms after configure (wedged Surface)",
                waited_ms
            )
            .into());
        }
        // It worked and then stopped (before the 5 s input ANR).
        if waited_ms >= 3_000 {
            return Err(format!(
                "submit_direct: input-buffer stall {}ms (no output either, produced={}, output buffers held={})",
                waited_ms, produced, held
            )
            .into());
        }
        if wait.warn_due(waited_ms) {
            log::warn!(
                "[mc-direct] dequeue_input stall {}ms produced={} held={} (produced=0 => codec emits no output after this seek/start)",
                waited_ms,
                produced,
                held
            );
        }
        Ok(false)
    }

    /// Direct-mode submit: same Annex-B conversion, raw FFI input queue.
    fn submit_direct(&mut self, annex_b: &[u8], pts_us: i64) -> Result<(), DecoderError> {
        // After an in-place switch the new representation's parameter sets go
        // in-band in front of its first (IDR) sample.
        let joined;
        let annex_b: &[u8] = match self.pending_csd.take() {
            Some(mut csd) => {
                csd.extend_from_slice(annex_b);
                joined = csd;
                &joined
            }
            None => annex_b,
        };
        // `try_submit` has the buffer already; a plain `submit` waits for one.
        let idx = loop {
            if let Some(idx) = self.input_slot.take() {
                break idx;
            }
            if self.poll_input_slot()? {
                continue;
            }
            // Bail promptly on teardown (seek/track-switch): the supervisor
            // treats an error while stop_flag is set as a clean teardown.
            if self.stop_requested() {
                return Err("submit_direct: stop signalled".into());
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        let direct = self.direct.as_ref().unwrap();
        unsafe {
            let mut cap: usize = 0;
            let buf = {
                let _l = direct.call_lock.lock().unwrap();
                ndk_sys::AMediaCodec_getInputBuffer(direct.raw, idx, &mut cap)
            };
            if buf.is_null() {
                return Err("getInputBuffer(direct) returned null".into());
            }
            let len = annex_b.len().min(cap);
            if len < annex_b.len() {
                warn_truncated(&mut self.truncation_warned, annex_b.len(), cap, pts_us);
            }
            std::ptr::copy_nonoverlapping(annex_b.as_ptr(), buf, len);
            let st = {
                let _l = direct.call_lock.lock().unwrap();
                ndk_sys::AMediaCodec_queueInputBuffer(direct.raw, idx, 0, len, pts_us as u64, 0)
            };
            if st != ndk_sys::media_status_t::AMEDIA_OK {
                return Err(self.direct_failure(format!("queueInputBuffer(direct): {:?}", st)));
            }
        }
        Ok(())
    }

    /// Direct-mode try_recv: dequeue an output buffer and wrap its index in
    /// a deferred-release frame.
    fn try_recv_direct(&mut self) -> Result<Option<DecodedVideoFrame>, DecoderError> {
        let direct = Arc::clone(self.direct.as_ref().unwrap());
        unsafe {
            let mut info: ndk_sys::AMediaCodecBufferInfo = std::mem::zeroed();
            let idx = {
                let _l = direct.call_lock.lock().unwrap();
                ndk_sys::AMediaCodec_dequeueOutputBuffer(direct.raw, &mut info, 0)
            };
            if idx >= 0 {
                direct.output_held.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                // Output moves, so a refused input is ordinary backpressure.
                self.input_wait = None;
                let pts_us = info.presentationTimeUs;
                let frame_idx = self.decoded_frame_idx;
                if self.last_decoded_pts_us >= 0 && pts_us < self.last_decoded_pts_us {
                    log::warn!(
                        "[mc-direct] BACKWARD #{} pts={}ms last={}ms",
                        frame_idx,
                        pts_us / 1000,
                        self.last_decoded_pts_us / 1000
                    );
                }
                self.last_decoded_pts_us = pts_us;
                self.decoded_frame_idx += 1;
                let hdr_meta = self
                    .pending_hdr_meta
                    .remove(&pts_us)
                    .or(self.static_hdr_meta);
                return Ok(Some(DecodedVideoFrame {
                    pts_us,
                    width: self.width,
                    height: self.height,
                    native: PlatformFrame::MediaCodecDirect(DirectVideoFrame {
                        codec: direct,
                        index: idx as usize,
                        released: std::sync::atomic::AtomicBool::new(false),
                    }),
                    desired_present_ns: 0,
                    color: self.color,
                    hdr_meta,
                }));
            }
            // Negative status codes: ndk_sys exposes them as i32 constants.
            const TRY_AGAIN: isize = -1; // AMEDIACODEC_INFO_TRY_AGAIN_LATER
            const FORMAT_CHANGED: isize = -2; // AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED
            const BUFFERS_CHANGED: isize = -3; // AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED
            match idx {
                TRY_AGAIN | BUFFERS_CHANGED => Ok(None),
                FORMAT_CHANGED => {
                    let fmt = {
                        let _l = direct.call_lock.lock().unwrap();
                        ndk_sys::AMediaCodec_getOutputFormat(direct.raw)
                    };
                    if !fmt.is_null() {
                        // Prefer the crop rect (true content size; NDK key
                        // "crop" as an AMediaFormat Rect — the Java-style
                        // crop-left/right int keys are absent here). The
                        // codec scales the crop to the surface, so this is
                        // what the aspect logic needs.
                        let crop_key = std::ffi::CString::new("crop").unwrap();
                        let (mut l, mut t, mut r, mut b) = (0i32, 0i32, 0i32, 0i32);
                        let (w, h) = if ndk_sys::AMediaFormat_getRect(
                            fmt,
                            crop_key.as_ptr(),
                            &mut l,
                            &mut t,
                            &mut r,
                            &mut b,
                        ) && r > l
                            && b > t
                        {
                            ((r - l + 1) as u32, (b - t + 1) as u32)
                        } else {
                            let get = |name: &str| -> Option<i32> {
                                let key = std::ffi::CString::new(name).unwrap();
                                let mut v: i32 = 0;
                                if ndk_sys::AMediaFormat_getInt32(fmt, key.as_ptr(), &mut v) {
                                    Some(v)
                                } else {
                                    None
                                }
                            };
                            (
                                get("width").unwrap_or(0).max(0) as u32,
                                get("height").unwrap_or(0).max(0) as u32,
                            )
                        };
                        if w > 0 && h > 0 {
                            self.width = w;
                            self.height = h;
                        }
                        log::info!("[mc-direct] output format: {}x{} (content)", w, h);
                        ndk_sys::AMediaFormat_delete(fmt);
                    }
                    Ok(None)
                }
                other => Err(self.direct_failure(format!("dequeueOutputBuffer(direct): {}", other))),
            }
        }
    }
}

impl HwVideoDecoder for MediaCodecDecoder {
    fn name(&self) -> &'static str {
        "MediaCodec"
    }

    fn error_context(&self) -> String {
        let (w, h) = self.configured_size;
        let mut s = format!(
            "{} {}x{} {}, frame {}",
            self.codec_label,
            w,
            h,
            if self.direct_window != 0 { "direct" } else { "image-reader" },
            self.decoded_frame_idx,
        );
        if self.direct_window != 0 {
            let open = OPEN_DIRECT_CODECS.load(std::sync::atomic::Ordering::Acquire);
            s.push_str(&format!(", open direct codecs {open}"));
            if let Some(n) = self.max_instances {
                s.push_str(&format!(", max instances {n}"));
            }
            if EXCLUSIVE_LEARNED.load(std::sync::atomic::Ordering::Acquire) {
                s.push_str(", safe handoff learned");
            }
            if self.prev_codec_wait_ms > 0 {
                s.push_str(&format!(", waited {}ms for the previous codec", self.prev_codec_wait_ms));
            }
            if self.retried_alone {
                s.push_str(", retried after the previous codec");
            }
            if self.slow_release() {
                s.push_str(&format!(", slow release (waited {}ms", self.slow_release_wait_ms));
                let last = LAST_DIRECT_DELETE_MS.load(std::sync::atomic::Ordering::Acquire);
                if last != 0 && self.created_ms != 0 {
                    s.push_str(&format!(", created {}ms after a delete", self.created_ms.saturating_sub(last)));
                }
                s.push(')');
            }
            if let Some((t, delete_us)) = *LAST_TEARDOWN.lock().unwrap_or_else(|e| e.into_inner()) {
                s.push_str(&format!(
                    ", previous codec {} stop {}ms, delete {}ms",
                    if t.parked { "parked" } else { "not parked" },
                    t.stop_us / 1000,
                    delete_us / 1000
                ));
            }
            if self.surface_wait_ms > 0 || self.surface_forced {
                s.push_str(&format!(
                    ", surface wait {}ms{}",
                    self.surface_wait_ms,
                    if self.surface_forced { " (forced)" } else { "" }
                ));
            }
            match &self.window_clear {
                Some(Ok(us)) => s.push_str(&format!(", window cleared {}ms", us / 1000)),
                Some(Err(e)) => s.push_str(&format!(", window clear failed: {e}")),
                None => {}
            }
        }
        s
    }

    /// Keep the codec across an ABR switch (direct mode, adaptive playback):
    /// same mime and Dolby Vision profile, same bit depth, transfer and
    /// gamut (a different output format needs a new codec), a picture
    /// within the configured maximum, and the same video window.
    fn try_reconfigure(&mut self, params: &VideoDecoderParams) -> bool {
        let Some(direct) = self.direct.as_ref() else {
            return false;
        };
        let mime = if params.dovi_profile.is_some() && self.keep_dv_nalus {
            "video/dolby-vision"
        } else {
            "video/hevc"
        };
        let window = direct.window.load(std::sync::atomic::Ordering::Acquire) as usize;
        let reason = if !self.adaptive {
            Some("no adaptive playback")
        } else if mime != self.direct_mime || params.dovi_profile != self.dovi_profile {
            Some("codec or Dolby Vision profile differs")
        } else if params.color.bit_depth != self.color.bit_depth
            || params.color.transfer != self.color.transfer
            || params.color.bt2020 != self.color.bt2020
        {
            Some("bit depth / transfer / gamut differs")
        } else if params.width > self.max_size.0 || params.height > self.max_size.1 {
            Some("larger than the configured maximum")
        } else if params.direct_window == 0 || params.direct_window != window {
            Some("video window changed")
        } else if self.stop_requested_codec() {
            Some("codec is stopping")
        } else {
            None
        };
        if let Some(why) = reason {
            log::info!(
                "MediaCodecDecoder: new codec for {}x{} ({})",
                params.width, params.height, why
            );
            return false;
        }
        let mut csd = Vec::new();
        for n in &params.hvcc_nalus {
            csd.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            csd.extend_from_slice(n);
        }
        self.pending_csd = Some(csd);
        self.configured_size = (params.width, params.height);
        self.width = params.width;
        self.height = params.height;
        self.color = params.color;
        self.static_hdr_meta = None;
        true
    }

    fn configure(&mut self, params: VideoDecoderParams) -> Result<(), DecoderError> {
        let mime = match params.codec {
            VideoCodec::Hevc => "video/hevc",
            VideoCodec::H264 => "video/avc",
        };

        // Direct mode: the codec renders straight into the host's video
        // Surface (HW plane carries HDR/HDR10+/DV to the display) — no
        // ImageReader, no GL involvement for video pixels.
        self.direct_window = params.direct_window;
        self.input_slot = None;
        self.input_wait = None;
        self.codec_label = mime.to_string();
        self.configured_size = (params.width, params.height);
        self.surface_wait_ms = 0;
        self.surface_forced = false;
        if self.direct_window != 0 {
            self.width = params.width;
            self.height = params.height;
            self.color = params.color;
            // Dolby Vision: prefer the platform DV decoder — it consumes
            // the RPU NALs and reconstructs full DV in the OS pipeline.
            // Falls back to the HEVC base layer (profiles 7/8 only;
            // profile 5 has no compatible BL and must error out).
            if let Some(p) = params.dovi_profile {
                self.keep_dv_nalus = true;
                match self.configure_direct(&params, "video/dolby-vision") {
                    Ok(()) => {
                        log::info!("MediaCodecDecoder: platform Dolby Vision decoder (profile {})", p);
                        return Ok(());
                    }
                    Err(e) => {
                        self.keep_dv_nalus = false;
                        if matches!(p, 7 | 8) {
                            log::warn!(
                                "MediaCodecDecoder: video/dolby-vision unavailable ({}) — \
                                 falling back to the HEVC base layer",
                                e
                            );
                        } else {
                            return Err(format!(
                                "Dolby Vision profile {} needs the platform DV decoder, \
                                 which failed: {}",
                                p, e
                            )
                            .into());
                        }
                    }
                }
            }
            return self.configure_direct(&params, mime);
        }

        // 32 physical NV12 surfaces ≈ 1.33 s of buffer at 24 fps.
        // Segment boundaries cause a ~1.5 s decoder stall (MediaCodec IDR
        // warmup + segment parse). With 16 images the 667 ms buffer drained
        // before the stall ended, triggering LATE + an aggressive drain that
        // skipped 2.7 s of content — visible freeze-then-jump every 6 s.
        // 32 images nearly covers the stall; combined with proportional
        // frame drain in player.rs the recovery is smooth.
        // 64 caused a device-level SIGABRT on the MT8696 (PowerVR driver
        // has a hard limit on AImageReader max_images for YUV_420_888).
        // Memory cost: 32 × ~1.4 MB (720p NV12) ≈ 45 MB.
        // 10-bit P010 is 2× that per pixel; above 1440p the 32-deep pool
        // would cost >0.5 GB of gralloc memory, so cap it at 16 there
        // (4K stalls recover via the LATE drain instead of the deep pool).
        let max_images = if params.color.bit_depth > 8
            && params.width as u64 * params.height as u64 > 2560 * 1440
        {
            16
        } else {
            32
        };

        // Surface pixel format:
        //   8-bit  → YUV_420_888: defined NV12-ish layout (Y + interleaved
        //            CbCr) that both EGL and Vulkan import without
        //            VkSamplerYcbcrConversion.
        //   10-bit → PRIVATE first: the HAL picks the decoder's own native
        //            10-bit layout, so the codec can always write it and
        //            EGL can always import it (only opaque to CPU/Vulkan).
        //            YCBCR_P010 second — it allocates fine on devices
        //            whose decoder can't actually fill it (MT8696: the
        //            codec accepted the surface and then no image ever
        //            arrived in the reader), so it's the riskier option.
        //            YUV_420_888 last (8-bit downconvert — PQ tonemapping
        //            still applies, just with banding).
        // AIMAGE_FORMAT_YCBCR_P010 is missing from ndk 0.9's enum;
        // construct it through the num_enum catch-all.
        const AIMAGE_FORMAT_YCBCR_P010: i32 = 0x36;
        let gpu_only = HardwareBufferUsage::GPU_SAMPLED_IMAGE | HardwareBufferUsage::CPU_READ_NEVER;
        let mut reader: Option<ImageReader> = None;
        if params.color.bit_depth > 8 {
            for (fmt, name) in [
                (ImageFormat::PRIVATE, "PRIVATE"),
                (ImageFormat::from(AIMAGE_FORMAT_YCBCR_P010), "YCBCR_P010"),
            ] {
                match ImageReader::new_with_usage(
                    params.width as i32,
                    params.height as i32,
                    fmt,
                    gpu_only,
                    max_images,
                ) {
                    Ok(r) => {
                        log::info!("MediaCodecDecoder: 10-bit surface pool = {}", name);
                        reader = Some(r);
                        break;
                    }
                    Err(e) => {
                        log::warn!("MediaCodecDecoder: {} ImageReader failed ({:?})", name, e);
                    }
                }
            }
        }
        let reader = match reader {
            Some(r) => r,
            None => ImageReader::new(
                params.width as i32,
                params.height as i32,
                ImageFormat::YUV_420_888,
                max_images,
            )
            .map_err(|e| -> DecoderError { format!("ImageReader::new: {:?}", e).into() })?,
        };

        let window = reader
            .window()
            .map_err(|e| -> DecoderError { format!("ImageReader::window: {:?}", e).into() })?;

        let codec = MediaCodec::from_decoder_type(mime).ok_or_else(|| -> DecoderError {
            format!("MediaCodec::from_decoder_type({}) returned None", mime).into()
        })?;

        let mut format = MediaFormat::new();
        format.set_str("mime", mime);
        format.set_i32("width", params.width as i32);
        format.set_i32("height", params.height as i32);
        format.set_i32("max-input-size", max_input_size(params.width, params.height));
        self.truncation_warned = false;
        if !params.hvcc_nalus.is_empty() {
            // Build Annex-B csd-0: start-code prefix + raw NALU body for each NALU.
            let mut csd = Vec::new();
            for n in &params.hvcc_nalus {
                csd.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                csd.extend_from_slice(n);
            }
            format.set_buffer("csd-0", &csd);
        }

        codec
            .configure(&format, Some(&window), MediaCodecDirection::Decoder)
            .map_err(|e| -> DecoderError { format!("MediaCodec::configure: {:?}", e).into() })?;
        codec
            .start()
            .map_err(|e| -> DecoderError { format!("MediaCodec::start: {:?}", e).into() })?;

        self.reader = Some(Arc::new(reader));
        self.codec = Some(codec);
        self.width = params.width;
        self.height = params.height;
        self.color = params.color;
        log::info!(
            "MediaCodecDecoder: configured {}, {}x{}, surface output",
            mime,
            params.width,
            params.height
        );
        Ok(())
    }

    fn try_submit(&mut self, sample: &[u8], pts_us: i64) -> Result<bool, DecoderError> {
        // Ask for the buffer first: converting the sample is not free, and it
        // may be offered many times before the codec takes it.
        if self.direct.is_some() && !self.poll_input_slot()? {
            return Ok(false);
        }
        self.submit(sample, pts_us).map(|()| true)
    }

    fn submit(&mut self, sample: &[u8], pts_us: i64) -> Result<(), DecoderError> {
        if self.codec.is_none() && self.direct.is_none() {
            return Err("submit before configure".into());
        }

        // `sample` is length-prefixed NALU (raw mdat). Convert to Annex-B
        // (start-code prefixed) — MediaCodec expects this for HEVC/H.264.
        // Slices into `sample`, joined straight into `annex_b`: no per-NALU
        // allocation and copy on the way (this runs for every video sample).
        let nalus = hevc_nalu_bodies(sample)
            .map_err(|e| -> DecoderError { format!("NALU parse: {}", e).into() })?;
        let mut annex_b = Vec::with_capacity(sample.len() + nalus.len() * 4);
        for n in nalus {
            // Harvest HDR metadata from prefix SEIs on the way in —
            // MediaCodec's Surface path doesn't surface SEI on output, so
            // pair it with the frame by pts (one access unit per submit).
            // Only bother for HDR streams; the parse is cheap but pointless
            // on the SDR ladder.
            let body = n;
            let nal_type = hevc::nal_unit_type(body);
            // Dolby Vision RPU / enhancement-layer NALs: the platform
            // video/dolby-vision decoder NEEDS them (keep_dv_nalus), but a
            // plain video/hevc decoder doesn't know them — most ignore
            // unspecified NAL types, some vendor decoders throw. On the
            // base-layer fallback drop them at the door.
            if !self.keep_dv_nalus
                && matches!(nal_type, Some(hevc::NAL_DV_RPU) | Some(hevc::NAL_DV_EL))
            {
                continue;
            }
            if self.color.is_hdr() && nal_type == Some(hevc::NAL_SEI_PREFIX) {
                {
                    let meta = hevc::parse_sei_hdr_metadata(body);
                    if let Some(hp) = meta.hdr10plus {
                        if self.pending_hdr_meta.is_empty() && self.decoded_frame_idx == 0 {
                            log::info!(
                                "[mc] stream carries HDR10+ dynamic metadata (ST 2094-40) — \
                                 direct mode forwards it to the display"
                            );
                        }
                        self.pending_hdr_meta.insert(
                            pts_us,
                            HdrFrameMeta {
                                peak_nits: hp.max_scl_nits,
                                avg_nits: Some(hp.avg_maxrgb_nits),
                            },
                        );
                        // Bound the map: stale entries pile up when frames
                        // get dropped inside the codec (flush, errors).
                        // 128 ≈ 5 s at 24 fps, far beyond codec latency.
                        while self.pending_hdr_meta.len() > 128 {
                            let oldest = *self.pending_hdr_meta.keys().next().unwrap();
                            self.pending_hdr_meta.remove(&oldest);
                        }
                    }
                    if let Some(cll) = meta.static_info.max_cll_nits {
                        self.seen_max_cll_nits = Some(cll);
                    }
                    // MaxCLL once seen, else the mastering-display peak. Sticky
                    // so alternating-SEI streams don't flip the peak each frame.
                    let peak = self
                        .seen_max_cll_nits
                        .or(meta.static_info.mastering_peak_nits);
                    if let Some(peak_nits) = peak {
                        let new = HdrFrameMeta { peak_nits, avg_nits: None };
                        if self.static_hdr_meta != Some(new) {
                            log::info!(
                                "[mc] static HDR metadata: peak {} nits (MaxCLL {:?}, mastering {:?})",
                                peak_nits,
                                meta.static_info.max_cll_nits,
                                meta.static_info.mastering_peak_nits
                            );
                            self.static_hdr_meta = Some(new);
                        }
                    }
                }
            }
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(n);
        }

        if self.direct.is_some() {
            return self.submit_direct(&annex_b, pts_us);
        }
        let codec = self.codec.as_ref().unwrap();

        // Retry until an input slot is free. Each wait is 5 ms; the codec
        // typically frees a slot within one frame interval (~33ms at 24fps).
        // If we stall here for a long time it means all output surfaces are
        // occupied (AHBs in the video channel), starving MediaCodec of buffers.
        let mut input_buf = {
            let mut retries = 0u32;
            loop {
                match codec
                    .dequeue_input_buffer(Duration::from_millis(5))
                    .map_err(|e| -> DecoderError { format!("dequeue_input_buffer: {:?}", e).into() })?
                {
                    DequeuedInputBufferResult::Buffer(b) => break b,
                    DequeuedInputBufferResult::TryAgainLater => {
                        if self.stop_requested() {
                            return Err("submit: stop signalled".into());
                        }
                        retries += 1;
                        if retries % 20 == 0 {
                            log::warn!("[mc] dequeue_input stall {}x5ms={} ms pts={}", retries, retries * 5, pts_us / 1000);
                        }
                    }
                }
            }
        };

        let dst = input_buf.buffer_mut();
        let copy_len = annex_b.len().min(dst.len());
        if copy_len < annex_b.len() {
            warn_truncated(&mut self.truncation_warned, annex_b.len(), dst.len(), pts_us);
        }
        unsafe {
            std::ptr::copy_nonoverlapping(
                annex_b.as_ptr(),
                dst.as_mut_ptr() as *mut u8,
                copy_len,
            );
        }

        codec
            .queue_input_buffer(input_buf, 0, copy_len, pts_us as u64, 0)
            .map_err(|e| -> DecoderError { format!("queue_input_buffer: {:?}", e).into() })?;

        Ok(())
    }

    fn try_recv(&mut self) -> Result<Option<DecodedVideoFrame>, DecoderError> {
        if self.direct.is_some() {
            return self.try_recv_direct();
        }
        let codec = self
            .codec
            .as_ref()
            .ok_or_else(|| -> DecoderError { "try_recv before configure".into() })?;
        let reader = self
            .reader
            .as_ref()
            .ok_or_else(|| -> DecoderError { "try_recv before configure".into() })?;

        // Drain the codec: dequeue one output buffer and release it to the
        // surface (render = true). This pushes the decoded frame into the
        // ImageReader's queue, where acquire_latest_image() can pick it up.
        let dequeued = codec
            .dequeue_output_buffer(Duration::ZERO)
            .map_err(|e| -> DecoderError { format!("dequeue_output_buffer: {:?}", e).into() })?;

        let pts_us = match dequeued {
            DequeuedOutputBufferInfoResult::Buffer(out) => {
                let pts = out.info().presentation_time_us();
                let idx = self.decoded_frame_idx;
                let delta = if self.last_decoded_pts_us >= 0 { pts - self.last_decoded_pts_us } else { 0 };
                if self.last_decoded_pts_us >= 0 && pts < self.last_decoded_pts_us {
                    log::warn!("[mc] BACKWARD #{} pts={}ms last={}ms Δ={}ms",
                        idx, pts / 1000, self.last_decoded_pts_us / 1000, delta / 1000);
                } else {
                    log::trace!("[mc] decoded #{} pts={}ms Δ={}ms",
                        idx, pts / 1000, delta / 1000);
                }
                self.last_decoded_pts_us = pts;
                self.decoded_frame_idx += 1;
                codec
                    .release_output_buffer(out, /* render = */ true)
                    .map_err(|e| -> DecoderError {
                        format!("release_output_buffer: {:?}", e).into()
                    })?;
                pts
            }
            DequeuedOutputBufferInfoResult::TryAgainLater => return Ok(None),
            DequeuedOutputBufferInfoResult::OutputFormatChanged => {
                let fmt = codec.output_format();
                if let (Some(w), Some(h)) = (fmt.i32("width"), fmt.i32("height")) {
                    self.width = w as u32;
                    self.height = h as u32;
                    log::info!("MediaCodec output format: {}x{}", w, h);
                }
                return Ok(None);
            }
            DequeuedOutputBufferInfoResult::OutputBuffersChanged => return Ok(None),
        };

        // Pull the freshly-rendered image off the surface in FIFO order.
        // release_output_buffer(render=true) is nearly synchronous for
        // ImageReader but may need a few retries. We MUST NOT return None
        // here after having consumed a MediaCodec output slot — doing so
        // leaves a frame stranded in ImageReader, and the next try_recv
        // would pair the next MediaCodec PTS with the stale image, causing
        // visible content to be displayed at the wrong timestamp.
        //
        // The wait is BOUNDED: on some devices a surface format that
        // allocated fine can still never be fed by the decoder (MT8696 +
        // YCBCR_P010: codec configures, reports the output format, and
        // then no image ever arrives) — an unbounded spin here hangs the
        // whole decoder task silently. 2 s is two orders of magnitude
        // above the normal latch latency; bail with a clear error so the
        // failure is visible in the log instead of a frozen black screen.
        let acquire_started = std::time::Instant::now();
        let mut acquire_retries = 0u32;
        let image = loop {
            match reader
                .acquire_next_image()
                .map_err(|e| -> DecoderError { format!("acquire_next_image: {:?}", e).into() })?
            {
                AcquireResult::Image(img) => break img,
                AcquireResult::MaxImagesAcquired => {
                    // All surfaces are held by AHB refs in the video channel.
                    // The sync producer (on another thread) must render+drop frames
                    // to free slots. Wait and retry — do NOT return None, which
                    // would strand this rendered frame and cause PTS/content mismatch.
                    // No time limit: a paused player legitimately holds every
                    // image. A teardown ends the wait instead; a 1 ms sleep
                    // (not yield_now) keeps it off a whole core on a TV SoC.
                    if self.stop_requested() {
                        return Err("try_recv: stop signalled while all images are held".into());
                    }
                    acquire_retries += 1;
                    if acquire_retries % 1000 == 0 {
                        log::warn!("[mc] MAX_IMAGES_ACQUIRED wait {}x1ms pts={}", acquire_retries, pts_us / 1000);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                AcquireResult::NoBufferAvailable => {
                    if acquire_started.elapsed() > Duration::from_secs(2) {
                        return Err(format!(
                            "ImageReader produced no image for 2s after \
                             release_output_buffer (pts={}ms) — surface format \
                             unsupported by this decoder?",
                            pts_us / 1000
                        )
                        .into());
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        };

        // Get the unowned HardwareBuffer reference from the Image and acquire
        // a strong ref, but keep the Image itself inside the frame: deleting
        // the AImage returns the slot to the ImageReader's free pool and lets
        // MediaCodec overwrite the pixels with a future frame while this one
        // is still queued for render (the scene-cut flicker). The slot is
        // held until the renderer's keepalive ring drops the last Arc clone.
        let hb_unowned = image
            .hardware_buffer()
            .map_err(|e| -> DecoderError { format!("Image::hardware_buffer: {:?}", e).into() })?;
        let buffer = Arc::new(SendableAhb::new(hb_unowned.acquire(), image, Arc::clone(reader)));

        // Re-attach HDR metadata harvested at submit time: the dynamic
        // (HDR10+) entry for exactly this pts, else the static fallback.
        let hdr_meta = self
            .pending_hdr_meta
            .remove(&pts_us)
            .or(self.static_hdr_meta);

        Ok(Some(DecodedVideoFrame {
            pts_us,
            width: self.width,
            height: self.height,
            native: PlatformFrame::HardwareBuffer(AndroidHardwareBufferFrame {
                buffer,
                width: self.width,
                height: self.height,
            }),
            desired_present_ns: 0,
            color: self.color,
            hdr_meta,
        }))
    }

    fn flush(&mut self) -> Result<(), DecoderError> {
        if let Some(codec) = self.codec.as_ref() {
            codec
                .flush()
                .map_err(|e| -> DecoderError { format!("MediaCodec::flush: {:?}", e).into() })?;
        }
        if let Some(direct) = self.direct.as_ref() {
            // Flush invalidates outstanding output indices; in-flight
            // DirectVideoFrames then no-op their releases (the codec
            // tolerates a release error, logged at trace).
            let _l = direct.call_lock.lock().unwrap();
            unsafe {
                ndk_sys::AMediaCodec_flush(direct.raw);
            }
        }
        // A flush takes every input buffer back.
        self.input_slot = None;
        self.input_wait = None;
        self.last_decoded_pts_us = -1;
        self.decoded_frame_idx = 0;
        self.pending_hdr_meta.clear();
        Ok(())
    }

    fn is_direct(&self) -> bool {
        self.direct_window != 0
    }

    fn set_stop_signal(&mut self, stop: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        self.stop_signal = Some(stop);
    }
}

impl Drop for MediaCodecDecoder {
    fn drop(&mut self) {
        // Direct mode: stop the codec NOW (disconnects the video Surface so
        // the next decoder can attach; invalidates in-flight frame indices,
        // which their release handles tolerate via the stopped flag). The
        // AMediaCodec object itself is deleted when the last Arc — possibly
        // held by a frame still queued in the channel — drops.
        if let Some(direct) = self.direct.take() {
            direct.stop();
        }
    }
}

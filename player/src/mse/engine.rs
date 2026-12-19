//! The MSE player: manifest → tracks → representation choice → segment
//! feeders appending fMP4 to `SourceBuffer`s → a `<video>` element that
//! decrypts (EME ClearKey), decodes, presents and keeps A/V in sync.
//!
//! Single-threaded (wasm32 without atomics): state lives in `Rc`/`RefCell`,
//! tasks are `spawn_local`, and every task re-checks the session
//! [generation](Inner::gen) after each await — a seek, a track switch or a
//! shutdown bumps it, which is how stale downloads and appends stop.
//!
//! Keys: the engine resolves each KID exactly as on the other platforms
//! (fixture ClearKeys, the host's `resolveKey`, or the wrapped licence v2
//! unwrapped in Rust) and hands the key to the browser's ClearKey CDM in a
//! JWK licence, one session per KID, before any segment protected by it is
//! appended. Keys are never logged. With `decrypt_in_engine` the engine
//! decrypts instead and appends clear fMP4 ([`fmp4`]) — the fallback for a
//! browser whose CDM misbehaves.
//!
//! Timeline: `SourceBuffer.timestampOffset` = −(first segment start + the
//! track's edit-list offset), so `video.currentTime` is the same 0-based
//! presentation time every other platform reports, the subtitle cues use and
//! the host seeks in. Edit lists are applied here, not by the browser (old
//! Chromium ignores them in MSE), so [`fmp4::prepare_init`] renames them away.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use js_sys::{Reflect, Uint8Array};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{EventTarget, HtmlCanvasElement, HtmlVideoElement, MediaKeys, MediaSource, SourceBuffer};

use super::fmp4::{self, InitInfo};
use super::subs::MseSubs;
use crate::abr::{self, AbrVideoProfile, BandwidthEstimator};
use crate::crypto::{parse_tenc, ClearKeyDecryptor, Decryptor, TrackCrypto};
use crate::manifest::Manifest;
use crate::net::{BoxError, HttpClient, LicenseResolver, RequestInterceptor, RequestKind};
use crate::tracks::audio::AudioRepresentation;
use crate::tracks::segment::Segment;
use crate::tracks::text::TextRepresentation;
use crate::tracks::video::VideoRepresentation;
use crate::tracks::Tracks;
use crate::wrapped_licence::{base64url_encode, LicenceClient, WrappedLicenceResolver};
use crate::{BufferConfig, BufferingReason, PlayerErrorKind, PlayerEvent, SubtitleStyle, TrackInfo, TrackKind};

/// Live engine objects, for finding what a released player leaves behind
/// (`census_json`, the test app's lifecycle scenario).
pub(super) mod census {
    use std::sync::atomic::{AtomicIsize, Ordering};
    pub static PLAYERS: AtomicIsize = AtomicIsize::new(0);
    pub static OVERLAYS: AtomicIsize = AtomicIsize::new(0);
    pub static FEEDERS: AtomicIsize = AtomicIsize::new(0);
    pub static TICKERS: AtomicIsize = AtomicIsize::new(0);
    pub static INITS: AtomicIsize = AtomicIsize::new(0);
    pub static INIT_BYTES: AtomicIsize = AtomicIsize::new(0);
    pub static MEDIA_SOURCES: AtomicIsize = AtomicIsize::new(0);

    /// Counts one live `what` until dropped.
    pub struct Live(&'static AtomicIsize, isize);
    impl Live {
        pub fn new(what: &'static AtomicIsize) -> Self {
            Self::weighted(what, 1)
        }
        pub fn weighted(what: &'static AtomicIsize, n: isize) -> Self {
            what.fetch_add(n, Ordering::Relaxed);
            Live(what, n)
        }
    }
    impl Drop for Live {
        fn drop(&mut self) {
            self.0.fetch_sub(self.1, Ordering::Relaxed);
        }
    }

    pub fn json() -> String {
        let g = |a: &AtomicIsize| a.load(Ordering::Relaxed);
        format!(
            r#"{{"players":{},"overlays":{},"feeders":{},"tickers":{},"initSegments":{},"initBytes":{},"mediaSources":{}}}"#,
            g(&PLAYERS), g(&OVERLAYS), g(&FEEDERS), g(&TICKERS), g(&INITS), g(&INIT_BYTES), g(&MEDIA_SOURCES)
        )
    }
}

/// Live engine objects as JSON (see [`census`]).
pub fn census_json() -> String {
    census::json()
}

/// Same up-switch budget as the bridge (`bridge::ABR_SAFETY_FACTOR`).
const ABR_SAFETY_FACTOR: f32 = 1.43;

/// What the player tells its host. `Player` events serialize exactly as on
/// every other platform; the two extra ones are what the bridge core
/// synthesizes there.
pub enum MseEvent {
    Player(PlayerEvent),
    /// The track list is known (`tracks()` is valid).
    TracksReady,
    /// The picture size changed (first frame, ABR switch).
    VideoSize(u32, u32),
    /// A start-up milestone (static name, `perf_now` ms) — reaches the host
    /// without any string formatting, for diagnosing engines where that
    /// is in doubt.
    Stage(&'static str, f64),
}

/// Media always kept behind the playhead, whatever the host asks: two 6 s
/// segments, so removal never touches the GOP being decoded.
const MIN_BACK_BUFFER_SECS: f64 = 12.0;

/// Start configuration (the bridge `StartConfig` plus the MSE knobs).
#[derive(Clone)]
pub struct MseOptions {
    pub start_position_ms: Option<f64>,
    pub start_fraction: Option<f32>,
    pub start_paused: bool,
    pub auto_select_subtitle: bool,
    pub preferred_audio_language: Option<String>,
    pub preferred_subtitle_language: Option<String>,
    /// Prefer E-AC-3 / AC-3 audio (a TV passes it on to the receiver).
    pub prefer_surround: bool,
    /// HDR representations allowed (the display/decoder handles them).
    pub hdr: bool,
    pub buffer: BufferConfig,
    /// Media kept behind the playhead, seconds (instant short seeks back).
    pub back_buffer_secs: f64,
    /// Decrypt in the engine and append clear fMP4 instead of using the
    /// browser's ClearKey CDM (fallback).
    pub decrypt_in_engine: bool,
    /// Dolby Vision representations allowed (the host app's DV setting). They
    /// play as their HDR10 base layer through MSE; needs `hdr` too.
    pub dolby_vision: bool,
    /// Play without audio (test knob).
    pub no_audio: bool,
    /// Starting video representation, as the bridge's `video_pref`:
    /// `"hdr"` (highest HDR10 rung), `"dv"` (highest Dolby Vision rung),
    /// or a height (`"1080"`: that rung). `None`: highest ≤720p.
    pub video_pref: Option<String>,
    /// Keep the starting representation (ABR off until `select_video_auto`).
    pub fixed_video: bool,
    /// Audio representations above this sample rate are dropped (a host
    /// that knows its target cannot decode them). `None`: no limit.
    pub max_audio_sample_rate: Option<u32>,
}

impl Default for MseOptions {
    fn default() -> Self {
        Self {
            start_position_ms: None,
            start_fraction: None,
            start_paused: false,
            auto_select_subtitle: false,
            preferred_audio_language: None,
            preferred_subtitle_language: None,
            prefer_surround: false,
            hdr: false,
            // A 2018/19 Samsung TV has ~100 MB free for the whole app.
            buffer: BufferConfig { max_secs: 30, min_secs: 30, max_bytes: 48 * 1024 * 1024, network_outage_secs: 120 },
            back_buffer_secs: 8.0,
            decrypt_in_engine: false,
            max_audio_sample_rate: None,
            dolby_vision: false,
            no_audio: false,
            video_pref: None,
            fixed_video: false,
        }
    }
}

/// What the host was last told about the playback state.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Reported {
    None,
    Buffering,
    Playing,
    Paused,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Kind {
    Video,
    Audio,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Kind::Video => "video",
            Kind::Audio => "audio",
        }
    }
}

/// An init segment fetched, its key made available, prepared for MSE.
struct InitEntry {
    /// As downloaded (the engine-decrypt path concatenates it with media).
    raw: Vec<u8>,
    /// What is appended: edit list renamed away (+ crypto boxes in
    /// engine-decrypt mode).
    appended: Vec<u8>,
    info: InitInfo,
    /// Engine-decrypt mode only.
    crypto: Option<TrackCrypto>,
    _live: (census::Live, census::Live),
}

struct Selection {
    video_adapt: usize,
    /// Indices of `tracks.video[video_adapt]` ABR may use.
    video_allowed: Vec<usize>,
    video_cur: usize,
    abr_auto: bool,
    audio: (usize, usize),
    text: Option<(usize, usize)>,
}

/// One SourceBuffer's bookkeeping.
struct Lane {
    sb: SourceBuffer,
    /// (start s, end s, bytes) of what was appended, for the memory cap.
    appended: VecDeque<(f64, f64, usize)>,
    done: bool,
    segment: u64,
}

struct Media {
    _live: census::Live,
    ms: MediaSource,
    url: String,
    video: Lane,
    audio: Option<Lane>,
}

#[derive(Default)]
struct Counters {
    stall_events: u64,
    pipeline_retries: u64,
    last_bandwidth: u64,
}

struct Inner {
    video: HtmlVideoElement,
    events: Box<dyn Fn(MseEvent)>,
    http: Arc<HttpClient>,
    decryptor: Arc<ClearKeyDecryptor>,
    opts: RefCell<MseOptions>,
    tracks: RefCell<Option<Tracks>>,
    sel: RefCell<Option<Selection>>,
    media: RefCell<Option<Media>>,
    gen: Cell<u32>,
    origin_secs: Cell<f64>,
    /// Media time = element time − `shift`. Each track's edit list is
    /// applied as `timestampOffset = shift − origin − edit`, with `shift` the
    /// largest edit of the selected tracks, so no timestamp goes negative:
    /// Chrome drops video frames with negative timestamps up to the next
    /// keyframe (measured: a −73 ms offset left video buffered from 2.93 s)
    /// and an encrypted audio frame cut at 0 fails to decode. A/V stays
    /// exact; positions and seeks are converted here, so the host still sees
    /// 0-based time.
    shift: Cell<f64>,
    /// Element time the engine itself just seeked to (start, rebuild): its
    /// `seeking` event is not a host seek and must not refeed.
    own_seek: Cell<Option<f64>>,
    inits: RefCell<HashMap<(Kind, u32), Rc<InitEntry>>>,
    abr: RefCell<BandwidthEstimator>,
    last_switch_ms: Cell<f64>,
    counters: RefCell<Counters>,
    shut: Cell<bool>,
    rebuilding: Cell<bool>,
    ready_sent: Cell<bool>,
    user_paused: Cell<bool>,
    resume_token: Cell<u32>,
    listeners: RefCell<Vec<(EventTarget, &'static str, Closure<dyn FnMut(web_sys::Event)>)>>,
    /// Built on first use (a subtitle selection): parsing the embedded fonts
    /// and setting up the ASS renderer is the slowest thing the player does
    /// on a TV, and most sessions never show subtitles.
    subs: RefCell<Option<Arc<MseSubs>>>,
    subs_canvas: Option<HtmlCanvasElement>,
    /// Style / inset set before the overlay exists, applied when it is built.
    pending_style: Cell<Option<SubtitleStyle>>,
    pending_inset: Cell<Option<u32>>,
    /// Where ASS frames render (installed on the overlay when it is built).
    ass_offload: RefCell<Option<Arc<dyn crate::renderers::subtitle::AssOffload>>>,
    text_active: Arc<StdMutex<Option<TextRepresentation>>>,
    text_target: Arc<AtomicU64>,
    text_stop_epoch: Arc<AtomicU64>,
    position_ms: Arc<AtomicU64>,
    picture: Cell<(u32, u32)>,
    // EME
    media_keys: RefCell<Option<MediaKeys>>,
    keys_busy: Cell<bool>,
    eme_kids: RefCell<HashSet<[u8; 16]>>,
    /// Sessions stay referenced for as long as the player lives.
    eme_sessions: RefCell<Vec<web_sys::MediaKeySession>>,
    last_pos_emit: Cell<f64>,
    last_stats_emit: Cell<f64>,
    /// Time spent hidden (ms) and when the current hidden period began. A
    /// TV freezes the page's JS while the app is in the background (18 s+
    /// measured) and resumes it with the clock jumped: every interval the
    /// engine measures uses `active_ms`, which leaves those periods out.
    suspended_ms: Cell<f64>,
    hidden_at: Cell<Option<f64>>,
    /// Bumped on every hide: a download that spanned one is no rate sample.
    suspend_epoch: Cell<u32>,
    /// Media position playback (re)started from (start, rebuild, seek) and
    /// whether the element has since played 1 s past it. ABR waits for that:
    /// a rung switch — a new init segment — appended before the first frame
    /// has been seen to leave Tizen's MSE at readyState 1 for good.
    play_from: Cell<f64>,
    played_since_start: Cell<bool>,
    /// Gap watchdog: element time and when it was last seen moving.
    stuck_at: Cell<(f64, f64)>,
    reported: Cell<Reported>,
    last_tick_time: Cell<f64>,
    /// Element time of a seek that left the buffer and has no data yet:
    /// until the new position is buffered, a moving `currentTime` is the old
    /// position settling, not playback.
    seek_pending: Cell<Option<f64>>,
    /// Element time the last such seek asked for (kept after the data came).
    seek_target: Cell<Option<f64>>,
    _live: census::Live,
}

/// The player handle the shell holds. Cheap to clone.
#[derive(Clone)]
pub struct MsePlayer(Rc<Inner>);

fn now_ms() -> f64 {
    crate::rt::perf_now_ms()
}

fn js_err(v: &JsValue) -> String {
    if let Some(e) = v.dyn_ref::<js_sys::Error>() {
        return format!("{}: {}", String::from(e.name()), String::from(e.message()));
    }
    if let Ok(n) = Reflect::get(v, &JsValue::from_str("name")) {
        if let Some(n) = n.as_string() {
            let m = Reflect::get(v, &JsValue::from_str("message")).ok().and_then(|m| m.as_string()).unwrap_or_default();
            return format!("{n}: {m}");
        }
    }
    v.as_string().unwrap_or_else(|| format!("{v:?}"))
}

fn is_quota(v: &JsValue) -> bool {
    js_err(v).contains("QuotaExceeded")
}

/// Wait for one `name` event on `target`. The listener is registered NOW
/// (before the returned future is first polled), so an operation started
/// right after cannot fire it unseen.
fn once(target: &EventTarget, name: &'static str) -> impl Future<Output = Option<web_sys::Event>> {
    let (tx, rx) = tokio::sync::oneshot::channel::<web_sys::Event>();
    let tx = Rc::new(RefCell::new(Some(tx)));
    let c = Closure::<dyn FnMut(web_sys::Event)>::new(move |e: web_sys::Event| {
        if let Some(t) = tx.borrow_mut().take() {
            let _ = t.send(e);
        }
    });
    let _ = target.add_event_listener_with_callback(name, c.as_ref().unchecked_ref());
    // Removed on drop, also when the future is dropped unpolled (the
    // operation it waits for threw): a listener left behind would call a
    // freed closure.
    let guard = Listener { target: target.clone(), name, closure: c };
    async move {
        let r = rx.await.ok();
        drop(guard);
        r
    }
}

struct Listener {
    target: EventTarget,
    name: &'static str,
    closure: Closure<dyn FnMut(web_sys::Event)>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.target.remove_event_listener_with_callback(self.name, self.closure.as_ref().unchecked_ref());
    }
}

async fn await_promise(p: Result<js_sys::Promise, JsValue>) -> Result<JsValue, JsValue> {
    JsFuture::from(p?).await
}

/// `appendBuffer` and wait for it to finish.
async fn append(sb: &SourceBuffer, data: &[u8]) -> Result<(), JsValue> {
    let done = once(sb.unchecked_ref(), "updateend");
    // A JS-side copy, not a view into wasm memory: Chromium reads the
    // appended bytes after appendBuffer() returns, and by then the engine
    // may have reused (or, growing memory, detached) the view's buffer —
    // measured as random "stream parsing failed" / audio decode errors.
    let copy = Uint8Array::from(data);
    sb.append_buffer_with_array_buffer_view(&copy)?;
    done.await;
    Ok(())
}

async fn remove(sb: &SourceBuffer, start: f64, end: f64) -> Result<(), JsValue> {
    if end <= start {
        return Ok(());
    }
    let done = once(sb.unchecked_ref(), "updateend");
    sb.remove(start, end)?;
    done.await;
    Ok(())
}

async fn idle(sb: &SourceBuffer) {
    while sb.updating() {
        once(sb.unchecked_ref(), "updateend").await;
    }
}

/// (start, end) of the buffered range holding `t` (a small gap tolerated).
fn range_at(ranges: &web_sys::TimeRanges, t: f64) -> Option<(f64, f64)> {
    for i in 0..ranges.length() {
        let (s, e) = (ranges.start(i).ok()?, ranges.end(i).ok()?);
        if t >= s - 0.3 && t < e {
            return Some((s, e));
        }
    }
    None
}

fn first_start(ranges: &web_sys::TimeRanges) -> Option<f64> {
    if ranges.length() > 0 {
        ranges.start(0).ok()
    } else {
        None
    }
}

fn mime(mime_type: &str, codecs: &str) -> String {
    format!("{mime_type}; codecs=\"{codecs}\"")
}

/// The codec string MSE is told for `r`. MSE has no Dolby Vision type
/// (`dvh1`/`dvhe` are rejected), so a DV profile 7/8 representation is
/// declared as its HDR10-compatible HEVC Main10 base layer and appended
/// unchanged — measured on a 2019 Samsung TV: profile 8.6 plays at 4K with
/// no sample-entry rewrite. Profile 5 has no such layer (pruned elsewhere).
fn mse_codecs(r: &VideoRepresentation) -> String {
    let c = r.codecs.as_str();
    if (c.starts_with("dvh1") || c.starts_with("dvhe")) && r.dv_base_layer_playable() {
        let level = match r.height {
            0..=1080 => 123,
            1081..=1440 => 150,
            _ => 153,
        };
        let entry = if c.starts_with("dvhe") { "hev1" } else { "hvc1" };
        return format!("{entry}.2.4.L{level}.90");
    }
    r.codecs.clone()
}

fn video_mime(r: &VideoRepresentation) -> String {
    mime(&r.mime_type, &mse_codecs(r))
}

fn lang_matches(track_lang: Option<&str>, want: &str) -> bool {
    let Some(have) = track_lang else { return false };
    let primary = |s: &str| s.split(['-', '_']).next().unwrap_or(s).to_ascii_lowercase();
    !want.is_empty() && primary(have) == primary(want)
}

fn base_url(manifest_url: &str) -> Result<String, String> {
    let mut url = url::Url::parse(manifest_url).map_err(|e| format!("manifest url: {e}"))?;
    url.path_segments_mut().map_err(|_| "manifest url has no path".to_string())?.pop();
    url.set_query(None);
    url.set_fragment(None);
    let b = url.to_string();
    Ok(if b.ends_with('/') { b } else { b + "/" })
}

/// Index of the segment playing at `t` (0-based seconds).
fn segment_at(segs: &[Segment], origin: f64, t: f64) -> usize {
    let mut idx = 0;
    for (i, s) in segs.iter().enumerate() {
        if s.start_time().as_secs_f64() - origin <= t + 0.001 {
            idx = i;
        } else {
            break;
        }
    }
    idx
}

fn video_info(r: &VideoRepresentation) -> TrackInfo {
    TrackInfo {
        representation_id: r.id,
        codec: r.codec_short().to_string(),
        bitrate_bps: r.bandwidth,
        width: Some(r.width),
        height: Some(r.height),
        fps: None,
        channels: None,
        sample_rate_hz: None,
        language: None,
        label: r.label(),
        hdr10: r.hdr10,
        dolby_vision: r.dolby_vision,
    }
}

fn audio_info(r: &AudioRepresentation, lang: Option<&str>) -> TrackInfo {
    TrackInfo {
        representation_id: r.id,
        codec: r.codec_short().to_string(),
        bitrate_bps: r.bandwidth,
        width: None,
        height: None,
        fps: None,
        channels: r.channels,
        sample_rate_hz: Some(r.audio_sampling_rate),
        language: lang.map(str::to_string),
        label: r.label(),
        hdr10: false,
        dolby_vision: false,
    }
}

fn error_kind_of(e: &(dyn std::error::Error + 'static), default: PlayerErrorKind) -> PlayerErrorKind {
    crate::net::request_error_kind(e).unwrap_or(default)
}

/// A wrapped-licence resolver that yields the raw key (for the CDM).
struct RawWrapped(WrappedLicenceResolver);

#[async_trait::async_trait]
impl LicenseResolver for RawWrapped {
    async fn resolve(&self, kid: [u8; 16]) -> Result<[u8; 16], BoxError> {
        // One thread: the !Send future is never moved (see rt/web.rs).
        struct SendFut<F>(std::pin::Pin<Box<F>>);
        unsafe impl<F> Send for SendFut<F> {}
        impl<F: Future> Future for SendFut<F> {
            type Output = F::Output;
            fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<F::Output> {
                self.0.as_mut().poll(cx)
            }
        }
        SendFut(Box::pin(self.0.resolve_raw(kid))).await
    }
}

impl MsePlayer {
    /// A player on `video` (and, for subtitles, `canvas` stacked on it).
    /// `events` receives everything the host is told.
    pub fn new(
        video: HtmlVideoElement,
        canvas: Option<HtmlCanvasElement>,
        interceptor: Option<Arc<dyn RequestInterceptor>>,
        events: Box<dyn Fn(MseEvent)>,
    ) -> Self {
        let http = Arc::new(HttpClient::new());
        if let Some(i) = interceptor {
            http.set_interceptor(i);
        }
        let inner = Rc::new(Inner {
            video,
            events,
            http,
            decryptor: Arc::new(ClearKeyDecryptor::new(HashMap::new())),
            opts: RefCell::new(MseOptions::default()),
            tracks: RefCell::new(None),
            sel: RefCell::new(None),
            media: RefCell::new(None),
            gen: Cell::new(0),
            origin_secs: Cell::new(0.0),
            shift: Cell::new(0.0),
            own_seek: Cell::new(None),
            inits: RefCell::new(HashMap::new()),
            abr: RefCell::new(BandwidthEstimator::default()),
            last_switch_ms: Cell::new(0.0),
            counters: RefCell::new(Counters::default()),
            shut: Cell::new(false),
            rebuilding: Cell::new(false),
            ready_sent: Cell::new(false),
            user_paused: Cell::new(false),
            resume_token: Cell::new(0),
            listeners: RefCell::new(Vec::new()),
            subs: RefCell::new(None),
            subs_canvas: canvas,
            pending_style: Cell::new(None),
            pending_inset: Cell::new(None),
            ass_offload: RefCell::new(None),
            text_active: Arc::new(StdMutex::new(None)),
            text_target: Arc::new(AtomicU64::new(0)),
            text_stop_epoch: Arc::new(AtomicU64::new(0)),
            position_ms: Arc::new(AtomicU64::new(0)),
            picture: Cell::new((0, 0)),
            media_keys: RefCell::new(None),
            keys_busy: Cell::new(false),
            eme_kids: RefCell::new(HashSet::new()),
            eme_sessions: RefCell::new(Vec::new()),
            last_pos_emit: Cell::new(0.0),
            last_stats_emit: Cell::new(0.0),
            suspended_ms: Cell::new(0.0),
            hidden_at: Cell::new(None),
            suspend_epoch: Cell::new(0),
            play_from: Cell::new(0.0),
            played_since_start: Cell::new(false),
            stuck_at: Cell::new((-1.0, 0.0)),
            reported: Cell::new(Reported::None),
            last_tick_time: Cell::new(-1.0),
            seek_pending: Cell::new(None),
            seek_target: Cell::new(None),
            _live: census::Live::new(&census::PLAYERS),
        });
        let p = MsePlayer(inner);
        p.stage("ctor_state");
        p.install_listeners();
        p.stage("ctor_listeners");
        p
    }

    /// The subtitle overlay, built on first call (see `Inner::subs`).
    fn subs(&self) -> Option<Arc<MseSubs>> {
        if let Some(s) = self.0.subs.borrow().as_ref() {
            return Some(Arc::clone(s));
        }
        let canvas = self.0.subs_canvas.clone()?;
        self.stage("subs_overlay_begin");
        let s = Arc::new(MseSubs::new(canvas)?);
        self.stage("subs_overlay_built");
        if let Some(st) = self.0.pending_style.take() {
            crate::VideoSink::set_subtitle_style(s.as_ref(), st);
        }
        if let Some(px) = self.0.pending_inset.take() {
            s.set_safe_bottom(px);
        }
        if let Some(off) = self.0.ass_offload.borrow().as_ref() {
            s.overlay.set_ass_offload(Arc::clone(off));
        }
        let (w, h) = self.0.picture.get();
        if w > 0 {
            s.set_picture(w, h);
        }
        *self.0.subs.borrow_mut() = Some(Arc::clone(&s));
        Some(s)
    }

    /// The overlay only if it already exists (never builds it).
    fn subs_if_built(&self) -> Option<Arc<MseSubs>> {
        self.0.subs.borrow().clone()
    }

    // --- licence ------------------------------------------------------------

    pub fn set_clear_keys(&self, keys: HashMap<[u8; 16], [u8; 16]>) {
        self.0.decryptor.add_keys(keys);
    }

    /// A host key lookup (`resolveKey`), consulted per KID not in the
    /// pre-seeded keys.
    pub fn set_license_resolver(&self, resolver: Arc<dyn LicenseResolver>) {
        self.0.decryptor.set_resolver(resolver);
    }

    /// Wrapped ClearKey v2 (docs/CLEARKEY_WRAPPED_LICENCE.md): per KID an
    /// ephemeral ECDH exchange; the key is unwrapped here (RustCrypto) and
    /// goes only to the CDM. Auth headers come from the interceptor
    /// (`RequestKind::License`).
    pub fn set_wrapped_licence(&self, url: String, client: LicenceClient) {
        log::info!("[licence] wrapped licence endpoint set ({:?})", client);
        let r = WrappedLicenceResolver::new(url, client, Arc::clone(&self.0.http));
        self.set_license_resolver(Arc::new(RawWrapped(r)));
    }

    // --- lifecycle ----------------------------------------------------------

    /// Load `manifest_url` and start playback with `opts`.
    pub fn start(&self, manifest_url: String, opts: MseOptions) {
        self.stage("start_enter");
        self.0.user_paused.set(opts.start_paused);
        log::info!(
            "[mse] protected content: {}",
            if opts.decrypt_in_engine { "decrypt in player (clear fMP4, no EME)" } else { "browser ClearKey CDM (EME)" }
        );
        *self.0.opts.borrow_mut() = opts;
        let me = self.clone();
        self.stage("start_spawned");
        spawn_local(async move {
            if let Err((kind, detail)) = me.open(&manifest_url).await {
                if !me.0.shut.get() {
                    me.error(kind, detail);
                }
            }
        });
        self.spawn_ticker();
    }

    pub fn shutdown(&self) {
        let i = &self.0;
        if i.shut.replace(true) {
            return;
        }
        i.gen.set(i.gen.get().wrapping_add(1));
        i.text_stop_epoch.fetch_add(1, Ordering::SeqCst);
        let _ = i.video.pause();
        if let Some(m) = i.media.borrow_mut().take() {
            let _ = web_sys::Url::revoke_object_url(&m.url);
        }
        let _ = i.video.remove_attribute("src");
        i.video.load();
        for (t, name, c) in i.listeners.borrow_mut().drain(..) {
            let _ = t.remove_event_listener_with_callback(name, c.as_ref().unchecked_ref());
        }
        for s in i.eme_sessions.borrow_mut().drain(..) {
            let _ = s.close();
        }
        if let Some(s) = self.subs_if_built() {
            s.clear();
            s.paint(0);
        }
        i.inits.borrow_mut().clear();
        log::info!("[mse] shut down");
    }

    fn emit(&self, ev: PlayerEvent) {
        match &ev {
            PlayerEvent::Playing => self.0.reported.set(Reported::Playing),
            PlayerEvent::Paused => self.0.reported.set(Reported::Paused),
            PlayerEvent::Buffering { .. } => self.0.reported.set(Reported::Buffering),
            _ => {}
        }
        (self.0.events)(MseEvent::Player(ev));
    }

    /// The element plays (its time advances, not paused, enough data) but
    /// the host was last told something else: report Ready (once) and
    /// Playing. The element's own events are not guaranteed after a seek
    /// that never completed (a gap at the start, jumped by `jump_gap`), and
    /// a host keeps its spinner up until it hears Playing.
    fn reconcile_playing(&self, t: f64) {
        let i = &self.0;
        let moved = (t - i.last_tick_time.replace(t)).abs() > 0.001;
        if let Some(target) = i.seek_pending.get() {
            // Ignore time moves until data for the new position is appended.
            if !self.buffered_both(target) {
                return;
            }
            i.seek_pending.set(None);
        }
        // After a seek the element counts as playing once its time has
        // advanced past the target, even at readyState 2 (some TVs never
        // raise it while playing); otherwise readyState >= 3 as usual.
        let past_target = i.seek_target.get().is_some_and(|s| t > s + 0.25);
        let enough = i.video.ready_state() >= 3 || (past_target && i.video.ready_state() >= 2);
        if !moved || i.video.paused() || !enough || i.reported.get() == Reported::Playing {
            return;
        }
        i.seek_target.set(None);
        if !i.ready_sent.replace(true) {
            self.emit(PlayerEvent::Ready { position: Duration::from_secs_f64(self.media_time()) });
        }
        log::info!("[mse] element is playing at {t:.2} s without a 'playing' event: reporting it");
        self.emit(PlayerEvent::Playing);
    }

    fn error(&self, kind: PlayerErrorKind, detail: String) {
        log::error!("[mse] fatal {kind:?}: {detail}");
        self.emit(PlayerEvent::Error { kind, detail });
    }

    /// Milliseconds on a clock that stands still while the page is hidden.
    fn active_ms(&self) -> f64 {
        let now = now_ms();
        let hidden_now = self.0.hidden_at.get().map(|t| now - t).unwrap_or(0.0);
        now - self.0.suspended_ms.get() - hidden_now
    }

    fn on_visibility(&self, hidden: bool) {
        let i = &self.0;
        let now = now_ms();
        if hidden {
            if i.hidden_at.get().is_none() {
                i.hidden_at.set(Some(now));
                i.suspend_epoch.set(i.suspend_epoch.get().wrapping_add(1));
                self.stage("hidden");
            }
        } else if let Some(t) = i.hidden_at.take() {
            i.suspended_ms.set(i.suspended_ms.get() + (now - t));
            self.stage("visible");
            log::info!("[mse] visible again after {:.1} s hidden (element paused={})", (now - t) / 1000.0, i.video.paused());
        }
    }

    fn stage(&self, name: &'static str) {
        (self.0.events)(MseEvent::Stage(name, now_ms()));
    }

    async fn open(&self, url: &str) -> Result<(), (PlayerErrorKind, String)> {
        let i = &self.0;
        self.stage("open");
        let manifest = Manifest::new(url.to_string(), &i.http)
            .await
            .map_err(|e| (error_kind_of(e.as_ref(), PlayerErrorKind::ManifestParse), format!("manifest: {e}")))?;
        self.stage("manifest_fetched");
        let base = base_url(url).map_err(|e| (PlayerErrorKind::ManifestParse, e))?;
        let mut tracks = Tracks::new(base, &manifest.mpd, &manifest.content, &i.http)
            .await
            .map_err(|e| (error_kind_of(e.as_ref(), PlayerErrorKind::ManifestParse), format!("tracks: {e}")))?;
        self.stage("tracks_parsed");
        if i.shut.get() {
            return Ok(());
        }
        {
            let o = i.opts.borrow();
            Self::prune(&mut tracks, o.max_audio_sample_rate, o.hdr && o.dolby_vision);
        }
        if tracks.video.is_empty() {
            return Err((PlayerErrorKind::Decoder, "no video representation this browser can play (MSE)".into()));
        }
        self.emit(PlayerEvent::ManifestLoaded {
            duration: tracks.duration,
            video_tracks: tracks.video.iter().map(|a| a.representations.len()).sum(),
            audio_tracks: tracks.audio.iter().map(|a| a.representations.len()).sum(),
            subtitle_tracks: tracks.text.iter().map(|a| a.representations.len()).sum(),
        });
        let origin = tracks.video[0].representations[0].segments.first().map(|s| s.start_time().as_secs_f64()).unwrap_or(0.0);
        i.origin_secs.set(origin);
        let sel = self.default_selection(&tracks);
        let start = {
            let o = i.opts.borrow();
            o.start_position_ms
                .map(|ms| ms / 1000.0)
                .or_else(|| o.start_fraction.map(|f| tracks.duration.as_secs_f64() * f.clamp(0.0, 1.0) as f64))
                .unwrap_or(0.0)
        };
        let text_pick = sel.text;
        *i.tracks.borrow_mut() = Some(tracks);
        *i.sel.borrow_mut() = Some(sel);
        (i.events)(MseEvent::TracksReady);
        self.emit(PlayerEvent::Prepared);
        if let Some((a, r)) = text_pick {
            self.select_subtitle(a, r);
        }
        self.emit(PlayerEvent::Buffering { reason: BufferingReason::Initial });
        self.rebuild(start).await;
        Ok(())
    }

    /// Drop what this browser's MSE cannot play (codec support, Dolby Vision
    /// without a playable base layer) and then-empty adaptation sets.
    fn prune(tracks: &mut Tracks, max_rate: Option<u32>, dv_allowed: bool) {
        for a in &mut tracks.video {
            a.representations.retain(|r| {
                let dv_ok = !r.dolby_vision || (dv_allowed && r.dv_base_layer_playable());
                let ok = dv_ok && MediaSource::is_type_supported(&video_mime(r));
                if !ok {
                    log::info!("[mse] video rep {} {}x{} {} not playable here — pruned", r.id, r.width, r.height, r.codecs);
                }
                ok
            });
            a.representations.sort_by_key(|r| r.bandwidth);
        }
        tracks.video.retain(|a| !a.representations.is_empty());
        for a in &mut tracks.audio {
            a.representations.retain(|r| {
                let rate_ok = max_rate.is_none_or(|m| r.audio_sampling_rate == 0 || r.audio_sampling_rate <= m);
                let ok = rate_ok && MediaSource::is_type_supported(&mime(&r.mime_type, &r.codecs));
                if !ok {
                    log::info!("[mse] audio rep {} {} {} Hz not playable here — pruned", r.id, r.codecs, r.audio_sampling_rate);
                }
                ok
            });
        }
        tracks.audio.retain(|a| !a.representations.is_empty());
    }

    fn audio_enabled(&self) -> bool {
        !self.0.opts.borrow().no_audio
    }

    fn profile(&self) -> AbrVideoProfile {
        if self.0.opts.borrow().hdr {
            AbrVideoProfile::HdrPreferred
        } else {
            AbrVideoProfile::SdrOnly
        }
    }

    fn default_selection(&self, tracks: &Tracks) -> Selection {
        let o = self.0.opts.borrow();
        let va = 0;
        let reps = &tracks.video[va].representations;
        let mut allowed = self.profile().filter_indices(reps);
        if allowed.is_empty() {
            allowed = (0..reps.len()).collect();
        }
        // Highest rung at or below 720p; ABR climbs from there (the bridge
        // default: the first segment decides the time to first picture).
        let pick_pref = |pref: &str| -> Option<usize> {
            let all = 0..reps.len();
            match pref {
                // MPDs often mis-signal colorimetry: fall back to the
                // highest 10-bit rung, as the bridge's `video_pref` does.
                "hdr" => all
                    .clone()
                    .filter(|&i| reps[i].hdr10 && !reps[i].dolby_vision)
                    .max_by_key(|&i| (reps[i].height, reps[i].bandwidth))
                    .or_else(|| all.filter(|&i| reps[i].is_10bit() && !reps[i].dolby_vision).max_by_key(|&i| (reps[i].height, reps[i].bandwidth))),
                "dv" => all.filter(|&i| reps[i].dolby_vision).max_by_key(|&i| (reps[i].height, reps[i].bandwidth)),
                h => {
                    let h: u32 = h.parse().ok()?;
                    all.filter(|&i| reps[i].height == h && !reps[i].dolby_vision).max_by_key(|&i| reps[i].bandwidth)
                }
            }
        };
        let preferred = o.video_pref.as_deref().and_then(pick_pref);
        if let (Some(p), Some(want)) = (o.video_pref.as_deref(), preferred) {
            log::info!("[mse] video_pref {p:?} → {}x{} {}", reps[want].width, reps[want].height, reps[want].codecs);
            if !allowed.contains(&want) {
                allowed.push(want);
                allowed.sort_by_key(|&i| reps[i].bandwidth);
            }
        } else if let Some(p) = o.video_pref.as_deref() {
            log::warn!("[mse] video_pref {p:?} matches no representation; default start rung");
        }
        let video_cur = preferred.unwrap_or_else(|| {
            allowed
                .iter()
                .copied()
                .filter(|&i| reps[i].height <= 720)
                .max_by_key(|&i| reps[i].height)
                .unwrap_or(allowed[0])
        });
        let surround = o.prefer_surround;
        let codec_ok = move |c: &str| if surround { c == "ec-3" || c == "ac-3" } else { c.starts_with("mp4a") };
        let lang_pick = o.preferred_audio_language.as_deref().and_then(|want| {
            let adapts = || tracks.audio.iter().enumerate().filter(|(_, a)| lang_matches(a.language(), want));
            adapts()
                .find_map(|(ai, a)| a.representations.iter().position(|r| codec_ok(&r.codecs)).map(|ri| (ai, ri)))
                .or_else(|| adapts().next().map(|(ai, _)| (ai, 0)))
        });
        let audio = lang_pick
            .or_else(|| {
                tracks
                    .audio
                    .iter()
                    .enumerate()
                    .find_map(|(ai, a)| a.representations.iter().position(|r| codec_ok(&r.codecs)).map(|ri| (ai, ri)))
            })
            .unwrap_or((0, 0));
        let text = o
            .preferred_subtitle_language
            .as_deref()
            .and_then(|want| tracks.text.iter().position(|a| lang_matches(a.language(), want) && !a.is_forced()))
            .or_else(|| (o.auto_select_subtitle && !tracks.text.is_empty()).then_some(0))
            .map(|a| (a, 0));
        log::info!(
            "[mse] start: video {}x{} {} ({} rungs allowed), audio {:?}, text {:?}",
            reps[video_cur].width,
            reps[video_cur].height,
            reps[video_cur].codecs,
            allowed.len(),
            audio,
            text
        );
        Selection { video_adapt: va, video_allowed: allowed, video_cur, abr_auto: !o.fixed_video, audio, text }
    }

    fn current_mimes(&self) -> Option<(String, Option<String>, f64)> {
        let t = self.0.tracks.borrow();
        let t = t.as_ref()?;
        let s = self.0.sel.borrow();
        let s = s.as_ref()?;
        let v = &t.video[s.video_adapt].representations[s.video_cur];
        let a = t.audio.get(s.audio.0).and_then(|a| a.representations.get(s.audio.1)).filter(|_| self.audio_enabled());
        Some((video_mime(v), a.map(|a| mime(&a.mime_type, &a.codecs)), t.duration.as_secs_f64()))
    }

    // --- MediaSource --------------------------------------------------------

    /// Tear down and rebuild the MediaSource at `position` (start, audio or
    /// manual video switch). New SourceBuffers take any codec.
    async fn rebuild(&self, position: f64) {
        let i = &self.0;
        let g = i.gen.get().wrapping_add(1);
        i.gen.set(g);
        i.rebuilding.set(true);
        i.ready_sent.set(false);
        if let Some(old) = i.media.borrow_mut().take() {
            let _ = web_sys::Url::revoke_object_url(&old.url);
        }
        // Init segments (and so the keys: MediaKeys on the element) before
        // the MediaSource is attached — the order known to work on Tizen.
        for kind in [Kind::Video, Kind::Audio] {
            if let Some((rep_id, _, init_seg)) = self.current_rep(kind) {
                if let Err((k, d)) = self.get_init(kind, rep_id, &init_seg).await {
                    if i.gen.get() == g && !i.shut.get() {
                        self.error(k, d);
                    }
                    return;
                }
            }
            if i.gen.get() != g || i.shut.get() {
                return;
            }
        }
        let shift = [Kind::Video, Kind::Audio]
            .iter()
            .filter_map(|&k| {
                let (id, _, _) = self.current_rep(k)?;
                i.inits.borrow().get(&(k, id)).map(|e| e.info.edit_secs())
            })
            .fold(0.0f64, f64::max);
        i.shift.set(shift);
        let ms = match MediaSource::new() {
            Ok(m) => m,
            Err(e) => return self.error(PlayerErrorKind::Decoder, format!("MediaSource: {}", js_err(&e))),
        };
        let url = match web_sys::Url::create_object_url_with_source(&ms) {
            Ok(u) => u,
            Err(e) => return self.error(PlayerErrorKind::Decoder, format!("createObjectURL: {}", js_err(&e))),
        };
        let opened = once(ms.unchecked_ref(), "sourceopen");
        i.video.set_src(&url);
        opened.await;
        self.stage("source_open");
        if i.gen.get() != g || i.shut.get() {
            return;
        }
        let Some((vmime, amime, duration)) = self.current_mimes() else { return };
        if duration > 0.0 {
            ms.set_duration(duration);
        }
        let vsb = match ms.add_source_buffer(&vmime) {
            Ok(s) => s,
            Err(e) => return self.error(PlayerErrorKind::Decoder, format!("addSourceBuffer({vmime}): {}", js_err(&e))),
        };
        let asb = match amime.as_deref() {
            Some(m) => match ms.add_source_buffer(m) {
                Ok(s) => Some(s),
                Err(e) => return self.error(PlayerErrorKind::Decoder, format!("addSourceBuffer({m}): {}", js_err(&e))),
            },
            None => None,
        };
        let lane = |sb| Lane { sb, appended: VecDeque::new(), done: false, segment: 0 };
        *i.media.borrow_mut() = Some(Media { _live: census::Live::new(&census::MEDIA_SOURCES), ms, url, video: lane(vsb), audio: asb.map(lane) });
        log::info!("[mse] MediaSource open ({vmime}, {amime:?}), starting at {position:.3}s (shift {:.1} ms)", shift * 1000.0);
        i.own_seek.set(Some(position + shift));
        i.video.set_current_time(position + shift);
        i.rebuilding.set(false);
        self.spawn_feeders(g, position);
        if !i.user_paused.get() {
            self.play_element();
        }
    }

    /// Flush both SourceBuffers and refeed from `position` (a seek outside
    /// what is buffered). Keeps the MediaSource.
    async fn refeed(&self, position: f64) {
        let i = &self.0;
        let g = i.gen.get().wrapping_add(1);
        i.gen.set(g);
        i.ready_sent.set(false);
        let sbs: Vec<SourceBuffer> = {
            let m = i.media.borrow();
            let Some(m) = m.as_ref() else { return };
            std::iter::once(m.video.sb.clone()).chain(m.audio.as_ref().map(|a| a.sb.clone())).collect()
        };
        // No abort(): an append cut off mid-segment left Chrome's parser
        // failing the next one. Appends are short; wait for them instead.
        for sb in &sbs {
            idle(sb).await;
            if i.gen.get() != g {
                return;
            }
            if let Err(e) = remove(sb, 0.0, f64::INFINITY).await {
                log::warn!("[mse] flush failed: {}", js_err(&e));
            }
            if i.gen.get() != g {
                return;
            }
        }
        self.low_start();
        if let Some(m) = i.media.borrow_mut().as_mut() {
            m.video.appended.clear();
            m.video.done = false;
            if let Some(a) = m.audio.as_mut() {
                a.appended.clear();
                a.done = false;
            }
        }
        self.spawn_feeders(g, position);
    }

    fn spawn_feeders(&self, g: u32, position: f64) {
        self.0.play_from.set(position);
        self.0.played_since_start.set(false);
        for kind in [Kind::Video, Kind::Audio] {
            if self.lane_sb(kind).is_none() {
                continue;
            }
            let me = self.clone();
            spawn_local(async move {
                if let Err((kind_err, detail)) = me.feed(kind, g, position).await {
                    if me.0.gen.get() == g && !me.0.shut.get() {
                        me.error(kind_err, detail);
                    }
                }
            });
        }
    }

    fn play_element(&self) {
        match self.0.video.play() {
            Ok(p) => {
                // One logger for the program's lifetime: a closure per call
                // leaked, and one per player could be called after release
                // (release interrupts a pending play(), which rejects).
                thread_local! {
                    static ON_REJECT: Closure<dyn FnMut(JsValue)> = Closure::new(|e: JsValue| {
                        log::warn!("[mse] video.play() rejected: {}", js_err(&e));
                    });
                }
                ON_REJECT.with(|cb| {
                    let _ = p.catch(cb);
                });
            }
            Err(e) => log::warn!("[mse] video.play(): {}", js_err(&e)),
        }
    }

    // --- EME ClearKey -------------------------------------------------------

    /// `MediaKeys` for org.w3.clearkey on the video element (once).
    async fn ensure_media_keys(&self) -> Result<MediaKeys, String> {
        let i = &self.0;
        loop {
            if let Some(mk) = i.media_keys.borrow().as_ref() {
                return Ok(mk.clone());
            }
            if !i.keys_busy.get() {
                break;
            }
            crate::rt::sleep(Duration::from_millis(20)).await;
        }
        i.keys_busy.set(true);
        let res = self.create_media_keys().await;
        i.keys_busy.set(false);
        let mk = res?;
        *i.media_keys.borrow_mut() = Some(mk.clone());
        Ok(mk)
    }

    async fn create_media_keys(&self) -> Result<MediaKeys, String> {
        let i = &self.0;
        let navigator = web_sys::window().ok_or("no window")?.navigator();
        // Every codec this title may use, so one MediaKeys covers ABR and
        // audio switches.
        let (videos, audios): (Vec<String>, Vec<String>) = {
            let t = i.tracks.borrow();
            let t = t.as_ref().ok_or("no tracks")?;
            let mut v: Vec<String> = t.video.iter().flat_map(|a| a.representations.iter().map(video_mime)).collect();
            let mut a: Vec<String> = t.audio.iter().flat_map(|a| a.representations.iter().map(|r| mime(&r.mime_type, &r.codecs))).collect();
            v.sort();
            v.dedup();
            a.sort();
            a.dedup();
            (v, a)
        };
        let caps = |list: &[String]| {
            let arr = js_sys::Array::new();
            for m in list {
                let c = js_sys::Object::new();
                let _ = Reflect::set(&c, &"contentType".into(), &JsValue::from_str(m));
                arr.push(&c);
            }
            arr
        };
        let config = js_sys::Object::new();
        let idt = js_sys::Array::new();
        idt.push(&"keyids".into());
        idt.push(&"cenc".into());
        let _ = Reflect::set(&config, &"initDataTypes".into(), &idt);
        let _ = Reflect::set(&config, &"videoCapabilities".into(), &caps(&videos));
        if !audios.is_empty() {
            let _ = Reflect::set(&config, &"audioCapabilities".into(), &caps(&audios));
        }
        let configs = js_sys::Array::new();
        configs.push(&config);
        let access: web_sys::MediaKeySystemAccess = await_promise(Ok(navigator.request_media_key_system_access("org.w3.clearkey", &configs)))
            .await
            .map_err(|e| format!("requestMediaKeySystemAccess(org.w3.clearkey): {}", js_err(&e)))?
            .unchecked_into();
        let mk: MediaKeys = await_promise(Ok(access.create_media_keys()))
            .await
            .map_err(|e| format!("createMediaKeys: {}", js_err(&e)))?
            .unchecked_into();
        await_promise(Ok(i.video.set_media_keys(Some(&mk))))
            .await
            .map_err(|e| format!("setMediaKeys: {}", js_err(&e)))?;
        self.stage("media_keys_attached");
        log::info!("[eme] org.w3.clearkey MediaKeys attached ({} video, {} audio types)", videos.len(), audios.len());
        Ok(mk)
    }

    /// Resolve the key for `kid` and give it to the CDM (one session per
    /// KID). Returns once the CDM has it.
    async fn ensure_cdm_key(&self, kid: [u8; 16]) -> Result<(), (PlayerErrorKind, String)> {
        let i = &self.0;
        if i.eme_kids.borrow().contains(&kid) {
            return Ok(());
        }
        let key = i
            .decryptor
            .ensure_key(kid)
            .await
            .map_err(|e| (PlayerErrorKind::LicenseResolver, format!("licence for KID {}: {e}", hex::encode(&kid[..4]))))?;
        if i.eme_kids.borrow().contains(&kid) {
            return Ok(()); // the other track resolved it meanwhile
        }
        let mk = self.ensure_media_keys().await.map_err(|e| (PlayerErrorKind::Decoder, e))?;
        let session = mk.create_session().map_err(|e| (PlayerErrorKind::Decoder, format!("createSession: {}", js_err(&e))))?;
        let kid_b64 = base64url_encode(&kid);
        let init = format!(r#"{{"kids":["{kid_b64}"]}}"#);
        let message = once(session.unchecked_ref(), "message");
        let init_bytes = Uint8Array::from(init.as_bytes());
        await_promise(Ok(session.generate_request_with_buffer_source("keyids", &init_bytes)))
            .await
            .map_err(|e| (PlayerErrorKind::Decoder, format!("generateRequest(keyids): {}", js_err(&e))))?;
        message.await;
        let mut licence = format!(
            r#"{{"keys":[{{"kty":"oct","kid":"{}","k":"{}"}}],"type":"temporary"}}"#,
            kid_b64,
            base64url_encode(&key)
        );
        let bytes = Uint8Array::from(licence.as_bytes());
        // The JS copy is the CDM's; scrub ours.
        // SAFETY: '0' is ASCII, so the string stays valid UTF-8.
        unsafe { licence.as_bytes_mut().fill(b'0') };
        let res = await_promise(Ok(session.update_with_buffer_source(&bytes))).await;
        bytes.fill(0, 0, bytes.length());
        res.map_err(|e| (PlayerErrorKind::Decoder, format!("MediaKeySession.update: {}", js_err(&e))))?;
        let mut statuses = Vec::new();
        if let Ok(ks) = Reflect::get(&session, &"keyStatuses".into()) {
            if let Ok(f) = Reflect::get(&ks, &"forEach".into()) {
                if let Some(f) = f.dyn_ref::<js_sys::Function>() {
                    let acc = Rc::new(RefCell::new(Vec::<String>::new()));
                    let acc2 = acc.clone();
                    let cb = Closure::<dyn FnMut(JsValue, JsValue)>::new(move |st: JsValue, _k: JsValue| {
                        acc2.borrow_mut().push(st.as_string().unwrap_or_default());
                    });
                    let _ = f.call1(&ks, cb.as_ref().unchecked_ref());
                    statuses = acc.borrow().clone();
                }
            }
        }
        log::info!("[eme] KID {} key statuses {:?}", hex::encode(&kid[..4]), statuses);
        i.eme_kids.borrow_mut().insert(kid);
        i.eme_sessions.borrow_mut().push(session);
        self.stage("cdm_key_ready");
        log::info!("[eme] key for KID {} handed to the CDM", hex::encode(&kid[..4]));
        Ok(())
    }

    // --- feeders ------------------------------------------------------------

    fn lane_sb(&self, kind: Kind) -> Option<SourceBuffer> {
        let m = self.0.media.borrow();
        let m = m.as_ref()?;
        match kind {
            Kind::Video => Some(m.video.sb.clone()),
            Kind::Audio => m.audio.as_ref().map(|a| a.sb.clone()),
        }
    }

    fn with_lane<R>(&self, kind: Kind, f: impl FnOnce(&mut Lane) -> R) -> Option<R> {
        let mut m = self.0.media.borrow_mut();
        let m = m.as_mut()?;
        match kind {
            Kind::Video => Some(f(&mut m.video)),
            Kind::Audio => m.audio.as_mut().map(f),
        }
    }

    /// Buffered seconds ahead of the playhead on `sb`.
    fn ahead(&self, sb: &SourceBuffer) -> f64 {
        let t = self.0.video.current_time();
        sb.buffered().ok().and_then(|r| range_at(&r, t)).map(|(_, e)| (e - t).max(0.0)).unwrap_or(0.0)
    }

    fn total_buffered_bytes(&self) -> usize {
        let m = self.0.media.borrow();
        let Some(m) = m.as_ref() else { return 0 };
        let sum = |l: &Lane| l.appended.iter().map(|x| x.2).sum::<usize>();
        sum(&m.video) + m.audio.as_ref().map(sum).unwrap_or(0)
    }

    async fn get_init(&self, kind: Kind, rep_id: u32, seg: &Segment) -> Result<Rc<InitEntry>, (PlayerErrorKind, String)> {
        if let Some(e) = self.0.inits.borrow().get(&(kind, rep_id)) {
            return Ok(Rc::clone(e));
        }
        let dl = seg
            .download(&self.0.http, RequestKind::InitSegment)
            .await
            .map_err(|e| (error_kind_of(e.as_ref(), PlayerErrorKind::Network), format!("{} init: {e}", kind.label())))?;
        let raw = dl.data;
        let in_engine = self.0.opts.borrow().decrypt_in_engine;
        let mut appended = raw.clone();
        let info = fmp4::prepare_init(&mut appended, in_engine);
        let mut crypto = None;
        if let Some(tenc) = parse_tenc(&raw) {
            let scheme = info.scheme.map(|s| String::from_utf8_lossy(&s).into_owned()).unwrap_or_else(|| "?".into());
            log::info!(
                "[mse] {} rep {} protected: scheme {} KID {}…",
                kind.label(),
                rep_id,
                scheme,
                hex::encode(&tenc.default_kid[..4])
            );
            if info.scheme.is_some_and(|s| &s != b"cenc") {
                log::warn!("[mse] scheme {scheme} is not cenc: ClearKey support on TVs is only known-good for cenc");
            }
            if in_engine {
                let decryptor: Arc<dyn Decryptor> = self.0.decryptor.clone();
                crypto = crate::player::net_io::setup_track_crypto(&raw, Some(decryptor), kind.label())
                    .await
                    .map_err(|e| (PlayerErrorKind::LicenseResolver, e.to_string()))?;
            } else {
                self.ensure_cdm_key(tenc.default_kid).await?;
            }
        }
        log::info!(
            "[mse] {} init rep {}: {:?} timescale={} edit={}",
            kind.label(),
            rep_id,
            info.sample_entry.map(|e| String::from_utf8_lossy(&e).into_owned()),
            info.timescale,
            info.edit_media_time
        );
        let bytes = (raw.len() + appended.len()) as isize;
        let _live = (census::Live::new(&census::INITS), census::Live::weighted(&census::INIT_BYTES, bytes));
        let e = Rc::new(InitEntry { raw, appended, info, crypto, _live });
        self.0.inits.borrow_mut().insert((kind, rep_id), Rc::clone(&e));
        Ok(e)
    }

    /// After a seek outside the buffer, under ABR: restart at most at the
    /// start rung (≤720p). The first segment is fetched whole before the
    /// first frame (a 6 s 4K segment is ~10 MB: 1.6-2.3 s on the TV), and
    /// ABR climbs back once 4 s are buffered.
    fn low_start(&self) {
        let i = &self.0;
        let t = i.tracks.borrow();
        let Some(t) = t.as_ref() else { return };
        let mut s = i.sel.borrow_mut();
        let Some(s) = s.as_mut() else { return };
        if !s.abr_auto {
            return;
        }
        let reps = &t.video[s.video_adapt].representations;
        let low = s.video_allowed.iter().copied().filter(|&k| reps[k].height <= 720).max_by_key(|&k| reps[k].height);
        if let Some(low) = low {
            if reps[low].bandwidth < reps[s.video_cur].bandwidth {
                log::info!("[abr] seek: restart at {}x{} (was {}x{})", reps[low].width, reps[low].height, reps[s.video_cur].width, reps[s.video_cur].height);
                s.video_cur = low;
                i.last_switch_ms.set(0.0);
            }
        }
    }

    /// The representation the next video segment comes from (ABR).
    fn pick_video(&self, ahead_s: f64) {
        let i = &self.0;
        let t = i.tracks.borrow();
        let Some(t) = t.as_ref() else { return };
        let mut s = i.sel.borrow_mut();
        let Some(s) = s.as_mut() else { return };
        if !s.abr_auto {
            return;
        }
        if !i.played_since_start.get() {
            return; // see Inner::play_from
        }
        let reps = &t.video[s.video_adapt].representations;
        let bws: Vec<u64> = s.video_allowed.iter().map(|&k| reps[k].bandwidth).collect();
        let est = i.abr.borrow().estimate();
        if est == 0 {
            return;
        }
        let cur_pos = s.video_allowed.iter().position(|&k| k == s.video_cur);
        let Some(pick) = abr::pick_representation(&bws, est, ABR_SAFETY_FACTOR, cur_pos) else { return };
        let want = s.video_allowed[pick];
        if want == s.video_cur {
            return;
        }
        let target_ms = i.opts.borrow().buffer.max_secs as i64 * 1000;
        let ahead_ms = (ahead_s * 1000.0) as i64;
        let up = reps[want].bandwidth > reps[s.video_cur].bandwidth;
        let since = self.active_ms() - i.last_switch_ms.get();
        let interval = abr::SWITCH_INTERVAL.as_millis() as f64;
        if up {
            if ahead_ms < abr::upswitch_min_buffer_ms(target_ms) || since < interval {
                return;
            }
        } else {
            let urgent = ahead_ms < abr::down_floor_ms(target_ms);
            if !urgent && (since < interval || abr::buffer_carries_rung(reps[s.video_cur].bandwidth, est, ahead_ms, target_ms)) {
                return;
            }
        }
        log::info!(
            "[abr] {}x{} → {}x{} ({} → {} kbps), estimate {} kbps, ahead {:.1}s",
            reps[s.video_cur].width,
            reps[s.video_cur].height,
            reps[want].width,
            reps[want].height,
            reps[s.video_cur].bandwidth / 1000,
            reps[want].bandwidth / 1000,
            est / 1000,
            ahead_s
        );
        s.video_cur = want;
        i.last_switch_ms.set(self.active_ms());
    }

    /// Segment list etc. of the CURRENT representation of `kind`.
    fn current_rep(&self, kind: Kind) -> Option<(u32, Vec<Segment>, Segment)> {
        let t = self.0.tracks.borrow();
        let t = t.as_ref()?;
        let s = self.0.sel.borrow();
        let s = s.as_ref()?;
        match kind {
            Kind::Video => {
                let r = &t.video[s.video_adapt].representations[s.video_cur];
                Some((r.id, r.segments.clone(), r.segment_init.clone()))
            }
            Kind::Audio => {
                if self.0.opts.borrow().no_audio {
                    return None;
                }
                let r = t.audio.get(s.audio.0)?.representations.get(s.audio.1)?;
                Some((r.id, r.segments.clone(), r.segment_init.clone()))
            }
        }
    }

    async fn feed(&self, kind: Kind, g: u32, position: f64) -> Result<(), (PlayerErrorKind, String)> {
        let _live = census::Live::new(&census::FEEDERS);
        let i = &self.0;
        let alive = || i.gen.get() == g && !i.shut.get();
        let origin = i.origin_secs.get();
        let Some((_, segs0, _)) = self.current_rep(kind) else { return Ok(()) };
        let mut idx = segment_at(&segs0, origin, position);
        drop(segs0);
        let mut appended_rep: Option<u32> = None;
        let mut announced_rep: Option<u32> = None;
        loop {
            if !alive() {
                return Ok(());
            }
            let Some(sb) = self.lane_sb(kind) else { return Ok(()) };
            // Room in the buffer?
            loop {
                if !alive() {
                    return Ok(());
                }
                let (max_secs, max_bytes) = {
                    let o = i.opts.borrow();
                    (o.buffer.max_secs.max(2) as f64, o.buffer.max_bytes as usize)
                };
                if self.ahead(&sb) < max_secs && self.total_buffered_bytes() < max_bytes {
                    break;
                }
                self.evict(kind, &sb).await;
                crate::rt::sleep(Duration::from_millis(400)).await;
            }
            if kind == Kind::Video {
                let ahead = self.ahead(&sb);
                self.pick_video(ahead);
            }
            let Some((rep_id, segs, init_seg)) = self.current_rep(kind) else { return Ok(()) };
            if idx >= segs.len() {
                self.with_lane(kind, |l| l.done = true);
                self.maybe_end_of_stream(g).await;
                return Ok(());
            }
            let init = self.get_init(kind, rep_id, &init_seg).await?;
            if !alive() {
                return Ok(());
            }
            if appended_rep != Some(rep_id) {
                idle(&sb).await;
                if !alive() {
                    return Ok(());
                }
                // see `Inner::shift`
                let offset = i.shift.get() - origin - init.info.edit_secs();
                // Through Reflect: the setter throws (InvalidStateError) in
                // states a plain web-sys setter cannot report.
                if let Err(e) = Reflect::set(&sb, &"timestampOffset".into(), &JsValue::from_f64(offset)) {
                    log::warn!("[mse] timestampOffset {offset}: {}", js_err(&e));
                }
                self.append_retry(kind, &sb, &init.appended, g).await?;
                appended_rep = Some(rep_id);
            }
            let seg = &segs[idx];
            let t0 = now_ms();
            let epoch0 = i.suspend_epoch.get();
            let Some(bytes) = self.download_retry(seg, g).await? else { return Ok(()) };
            let elapsed = Duration::from_secs_f64(((now_ms() - t0) / 1000.0).max(0.001));
            // A download the page was hidden through measured the freeze.
            if kind == Kind::Video && i.suspend_epoch.get() == epoch0 && i.hidden_at.get().is_none() {
                if let Some(bps) = i.abr.borrow_mut().sample(bytes.len(), elapsed) {
                    i.counters.borrow_mut().last_bandwidth = bps;
                }
            }
            if !alive() {
                return Ok(());
            }
            let len = if let Some(tc) = init.crypto.as_ref() {
                // Engine-decrypt fallback: decrypt, then hide the crypto boxes.
                let mut data = Vec::with_capacity(init.raw.len() + bytes.len());
                data.extend_from_slice(&init.raw);
                data.extend_from_slice(&bytes);
                drop(bytes);
                crate::player::net_io::decrypt_segment_in_place_cooperative(&mut data, Some(tc))
                    .await
                    .map_err(|e| (PlayerErrorKind::Decoder, format!("{} segment {idx} decrypt: {e}", kind.label())))?;
                let mut media = data.split_off(init.raw.len());
                drop(data);
                fmp4::clear_media(&mut media);
                if !alive() {
                    return Ok(());
                }
                self.append_retry(kind, &sb, &media, g).await?;
                media.len()
            } else {
                if log::log_enabled!(log::Level::Debug) && appended_rep.is_some() && announced_rep.is_none() {
                    let h = bytes.iter().take(4096).fold(0x811c9dc5u32, |h, &x| (h ^ x as u32).wrapping_mul(0x01000193));
                    log::debug!("[mse] {} first segment {} bytes, fnv(head 4096)={:08x}, init {} bytes", kind.label(), bytes.len(), h, init.appended.len());
                }
                self.append_retry(kind, &sb, &bytes, g).await?;
                bytes.len()
            };
            let (s0, s1) = (seg.start_time().as_secs_f64() - origin, seg.end_time().as_secs_f64() - origin);
            self.with_lane(kind, |l| {
                l.appended.push_back((s0, s1, len));
                l.segment = idx as u64;
            });
            if announced_rep.is_none() {
                self.stage(if kind == Kind::Video { "first_video_append" } else { "first_audio_append" });
            }
            if announced_rep != Some(rep_id) {
                announced_rep = Some(rep_id);
                self.announce(kind);
            }
            idx += 1;
            self.evict(kind, &sb).await;
        }
    }

    fn announce(&self, kind: Kind) {
        let info = {
            let t = self.0.tracks.borrow();
            let Some(t) = t.as_ref() else { return };
            let s = self.0.sel.borrow();
            let Some(s) = s.as_ref() else { return };
            match kind {
                Kind::Video => video_info(&t.video[s.video_adapt].representations[s.video_cur]),
                Kind::Audio => {
                    let Some(a) = t.audio.get(s.audio.0) else { return };
                    let Some(r) = a.representations.get(s.audio.1) else { return };
                    audio_info(r, a.language())
                }
            }
        };
        let kind = if kind == Kind::Video { TrackKind::Video } else { TrackKind::Audio };
        self.emit(PlayerEvent::TrackChanged { kind, info });
    }

    async fn download_retry(&self, seg: &Segment, g: u32) -> Result<Option<bytes::Bytes>, (PlayerErrorKind, String)> {
        let outage_ms = self.0.opts.borrow().buffer.network_outage_secs as f64 * 1000.0;
        let started = self.active_ms();
        let mut delay = 500u64;
        loop {
            match seg.download_bytes(&self.0.http, RequestKind::Segment).await {
                Ok((b, _)) => return Ok(Some(b)),
                Err(e) => {
                    let kind = error_kind_of(e.as_ref(), PlayerErrorKind::Network);
                    // A link the host cannot resolve, or a refusal, is not an
                    // outage: fail at once (`link_unavailable` et al.).
                    let fatal = matches!(kind, PlayerErrorKind::LinkUnavailable | PlayerErrorKind::Interceptor)
                        || matches!(kind, PlayerErrorKind::Http { status } if (400..500).contains(&status) && status != 408 && status != 429);
                    if fatal || self.active_ms() - started > outage_ms {
                        return Err((kind, format!("segment: {e}")));
                    }
                    log::warn!("[mse] segment download failed ({e}); retrying in {delay} ms");
                    self.0.counters.borrow_mut().pipeline_retries += 1;
                    crate::rt::sleep(Duration::from_millis(delay)).await;
                    delay = (delay * 2).min(4000);
                    if self.0.gen.get() != g || self.0.shut.get() {
                        return Ok(None);
                    }
                }
            }
        }
    }

    /// Append, making room on QuotaExceededError (TV memory) and retrying.
    async fn append_retry(&self, kind: Kind, sb: &SourceBuffer, data: &[u8], g: u32) -> Result<(), (PlayerErrorKind, String)> {
        let mut quota_hits = 0;
        loop {
            idle(sb).await;
            if self.0.gen.get() != g || self.0.shut.get() {
                return Ok(());
            }
            match append(sb, data).await {
                Ok(()) => return Ok(()),
                Err(e) if is_quota(&e) && quota_hits < 30 => {
                    quota_hits += 1;
                    log::warn!("[mse] {} QuotaExceeded ({} KiB); evicting and waiting", kind.label(), data.len() / 1024);
                    self.evict_hard(kind, sb).await;
                    crate::rt::sleep(Duration::from_millis(500)).await;
                }
                Err(e) => {
                    if self.0.gen.get() != g {
                        return Ok(());
                    }
                    let detail = match self.0.video.error() {
                        Some(me) => format!("{} append: {} (media error {} {})", kind.label(), js_err(&e), me.code(), me.message()),
                        None => format!("{} append: {}", kind.label(), js_err(&e)),
                    };
                    return Err((PlayerErrorKind::Decoder, detail));
                }
            }
        }
    }

    /// Element-time end of the newest appended segment of `kind` that ends at
    /// or before `limit` (element seconds): a segment boundary, where the
    /// next segment starts on an IDR.
    fn boundary_before(&self, kind: Kind, limit: f64) -> Option<f64> {
        let shift = self.0.shift.get();
        let m = self.0.media.borrow();
        let m = m.as_ref()?;
        let lane = if kind == Kind::Video { &m.video } else { m.audio.as_ref()? };
        lane.appended.iter().map(|x| x.1 + shift).filter(|&b| b <= limit).fold(None, |a: Option<f64>, b| Some(a.map_or(b, |a| a.max(b))))
    }

    /// `SourceBuffer.remove(0, boundary)` for a segment boundary. The UA must
    /// also drop every frame that depends on what it removed, up to the next
    /// random access point; cutting mid-GOP near the playhead made Samsung's
    /// implementation lose or corrupt references of frames still being
    /// decoded. A boundary is an IDR, so the cut stops 0.5 s short of it:
    /// the dependents it drags along are the tail of the segment before.
    async fn remove_before_boundary(&self, kind: Kind, sb: &SourceBuffer, boundary: f64) -> bool {
        let Some(start) = sb.buffered().ok().as_ref().and_then(first_start) else { return false };
        let cut = boundary - 0.5;
        if cut - start < 1.0 {
            return false;
        }
        idle(sb).await;
        if remove(sb, 0.0, cut).await.is_err() {
            return false;
        }
        let cut_media = boundary - self.0.shift.get();
        self.with_lane(kind, |l| {
            while l.appended.front().is_some_and(|x| x.1 <= cut_media + 1e-6) {
                l.appended.pop_front();
            }
        });
        true
    }

    /// Drop whole segments far behind the playhead (never mid-GOP, never
    /// closer than [`MIN_BACK_BUFFER_SECS`]). Runs after every append but only
    /// acts once a full segment has fallen out of the window.
    async fn evict(&self, kind: Kind, sb: &SourceBuffer) {
        let back = self.0.opts.borrow().back_buffer_secs.max(MIN_BACK_BUFFER_SECS);
        let t = self.0.video.current_time();
        if let Some(b) = self.boundary_before(kind, t - back) {
            self.remove_before_boundary(kind, sb, b).await;
        }
    }

    /// Out of quota: free whole segments, keeping at least the segment under
    /// the playhead plus the one before it.
    async fn evict_hard(&self, kind: Kind, sb: &SourceBuffer) {
        let t = self.0.video.current_time();
        if let Some(b) = self.boundary_before(kind, t - 1.0) {
            self.remove_before_boundary(kind, sb, b).await;
        }
    }

    async fn maybe_end_of_stream(&self, g: u32) {
        let (ms, all_done, sbs) = {
            let m = self.0.media.borrow();
            let Some(m) = m.as_ref() else { return };
            let done = m.video.done && m.audio.as_ref().map(|a| a.done).unwrap_or(true);
            let sbs: Vec<SourceBuffer> = std::iter::once(m.video.sb.clone()).chain(m.audio.as_ref().map(|a| a.sb.clone())).collect();
            (m.ms.clone(), done, sbs)
        };
        if !all_done {
            return;
        }
        for sb in &sbs {
            idle(sb).await;
        }
        if self.0.gen.get() != g {
            return;
        }
        if ms.ready_state() == web_sys::MediaSourceReadyState::Open {
            log::info!("[mse] all segments appended → endOfStream");
            let _ = ms.end_of_stream();
        }
    }

    // --- element events -----------------------------------------------------

    fn listen(&self, target: &EventTarget, name: &'static str, f: impl FnMut(web_sys::Event) + 'static) {
        let c = Closure::<dyn FnMut(web_sys::Event)>::new(f);
        let _ = target.add_event_listener_with_callback(name, c.as_ref().unchecked_ref());
        self.0.listeners.borrow_mut().push((target.clone(), name, c));
    }

    fn install_listeners(&self) {
        let v: EventTarget = self.0.video.clone().unchecked_into();
        let weak = Rc::downgrade(&self.0);
        let up = move || weak.upgrade().map(MsePlayer);
        let u = up.clone();
        self.listen(&v, "waiting", move |_| {
            let Some(p) = u() else { return };
            if p.0.rebuilding.get() || p.0.shut.get() {
                return;
            }
            let reason = if p.0.video.seeking() { BufferingReason::Seek } else { BufferingReason::Stall };
            if matches!(reason, BufferingReason::Stall) && p.0.ready_sent.get() {
                p.0.counters.borrow_mut().stall_events += 1;
            }
            p.emit(PlayerEvent::Buffering { reason });
        });
        let u = up.clone();
        self.listen(&v, "playing", move |_| {
            if let Some(p) = u() {
                p.emit(PlayerEvent::Playing);
            }
        });
        let u = up.clone();
        // Paused / Playing follow the element, whoever drove it: the TV
        // pauses the element itself when the app goes to the background and
        // resumes it on return (Home → back), with no call from the host.
        self.listen(&v, "pause", move |_| {
            if let Some(p) = u() {
                if !p.0.rebuilding.get() && p.0.media.borrow().is_some() {
                    if !p.0.user_paused.get() {
                        log::info!("[mse] element paused by the platform (hidden={})", p.0.hidden_at.get().is_some());
                    }
                    p.emit(PlayerEvent::Paused);
                }
            }
        });
        let u = up.clone();
        self.listen(&v, "canplay", move |_| {
            let Some(p) = u() else { return };
            if !p.0.ready_sent.replace(true) {
                let pos = Duration::from_secs_f64(p.media_time());
                p.emit(PlayerEvent::Ready { position: pos });
                if p.0.user_paused.get() {
                    p.emit(PlayerEvent::Paused);
                }
            }
        });
        let u = up.clone();
        self.listen(&v, "seeking", move |_| {
            let Some(p) = u() else { return };
            if p.0.rebuilding.get() || p.0.shut.get() || p.0.media.borrow().is_none() {
                return;
            }
            let t = p.0.video.current_time();
            if let Some(own) = p.0.own_seek.take() {
                if (own - t).abs() < 0.05 {
                    return;
                }
            }
            if !p.buffered_both(t) {
                let m = p.media_time();
                log::info!("[mse] seek to {m:.3}s outside the buffer → refeed");
                p.0.seek_pending.set(Some(t));
                p.0.seek_target.set(Some(t));
                let me = p.clone();
                spawn_local(async move { me.refeed(m).await });
            } else {
                p.0.seek_pending.set(None);
            }
        });
        let u = up.clone();
        self.listen(&v, "ended", move |_| {
            if let Some(p) = u() {
                p.emit(PlayerEvent::EndOfStream);
            }
        });
        let u = up.clone();
        self.listen(&v, "error", move |_| {
            let Some(p) = u() else { return };
            if p.0.shut.get() || p.0.video.src().is_empty() {
                return;
            }
            let err = p.0.video.error();
            if err.as_ref().is_some_and(|e| e.code() == 3) {
                let audio_side = err.as_ref().is_some_and(|e| e.message().to_ascii_lowercase().contains("audio"));
                if p.recover_audio(audio_side) {
                    return;
                }
            }
            let detail = err
                .map(|e| format!("media error {}: {}", e.code(), e.message()))
                .unwrap_or_else(|| "media error".into());
            p.error(PlayerErrorKind::Decoder, detail);
        });
        if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
            let d: EventTarget = doc.clone().unchecked_into();
            let u = up.clone();
            self.listen(&d, "visibilitychange", move |_| {
                if let Some(p) = u() {
                    p.on_visibility(doc.hidden());
                }
            });
        }
        // A key the CDM was never given (content KID not in the tenc we read).
        let u = up;
        self.listen(&v, "encrypted", move |e| {
            let Some(p) = u() else { return };
            let t = Reflect::get(&e, &"initDataType".into()).ok().and_then(|x| x.as_string()).unwrap_or_default();
            log::debug!("[eme] encrypted event ({t}); {} KIDs given to the CDM", p.0.eme_kids.borrow().len());
        });
    }

    /// A decode error the audio caused (`audio_side`: the element's message
    /// says so), or one while > 48 kHz audio plays (the usual case of a
    /// decoder that accepts a configuration it cannot play): drop the audio
    /// representation that played and rebuild at the same position on
    /// another. An MSE implementation can claim support it does not have,
    /// so no capability check catches this up front. `false` when it does not
    /// apply or no other audio is left (the error is then fatal).
    fn recover_audio(&self, audio_side: bool) -> bool {
        let i = &self.0;
        let pos = self.media_time();
        {
            let mut t = i.tracks.borrow_mut();
            let Some(t) = t.as_mut() else { return false };
            let mut s = i.sel.borrow_mut();
            let Some(s) = s.as_mut() else { return false };
            let Some(failed) = t.audio.get(s.audio.0).and_then(|a| a.representations.get(s.audio.1)).cloned() else {
                return false;
            };
            if !audio_side && failed.audio_sampling_rate <= 48_000 {
                return false;
            }
            let others = t.audio.iter().map(|a| a.representations.len()).sum::<usize>();
            if others < 2 {
                return false;
            }
            for a in &mut t.audio {
                a.representations.retain(|r| r.id != failed.id);
            }
            t.audio.retain(|a| !a.representations.is_empty());
            s.audio = (0, 0);
            log::warn!(
                "[mse] decode error on audio {} ({}, {} Hz): dropped, continuing on {} at {:.1} s",
                failed.id,
                failed.codecs,
                failed.audio_sampling_rate,
                t.audio[0].representations[0].codecs,
                pos
            );
        }
        // Now, not when the rebuild task runs: the feeders' appends fail on
        // the errored element right away and must read as stale, not fatal.
        i.gen.set(i.gen.get().wrapping_add(1));
        i.rebuilding.set(true);
        (i.events)(MseEvent::TracksReady);
        self.emit(PlayerEvent::Buffering { reason: BufferingReason::TrackSwitch });
        let me = self.clone();
        spawn_local(async move { me.rebuild(pos).await });
        true
    }

    fn buffered_both(&self, t: f64) -> bool {
        let m = self.0.media.borrow();
        let Some(m) = m.as_ref() else { return false };
        let has = |sb: &SourceBuffer| sb.buffered().ok().and_then(|r| range_at(&r, t)).is_some();
        has(&m.video.sb) && m.audio.as_ref().map(|a| has(&a.sb)).unwrap_or(true)
    }

    // --- periodic: position, stats, subtitles -------------------------------

    fn spawn_ticker(&self) {
        let weak = Rc::downgrade(&self.0);
        spawn_local(async move {
            let _live = census::Live::new(&census::TICKERS);
            loop {
                let Some(p) = weak.upgrade().map(MsePlayer) else { return };
                if p.0.shut.get() {
                    return;
                }
                let sub_active = p.0.text_active.lock().unwrap().is_some();
                p.tick();
                drop(p);
                // Subtitles want frame-rate updates only while a track shows.
                if sub_active {
                    crate::rt::animation_frame().await;
                } else {
                    crate::rt::sleep(Duration::from_millis(250)).await;
                }
            }
        });
    }

    fn tick(&self) {
        let i = &self.0;
        let t = self.media_time();
        let pos_ms = t * 1000.0;
        self.jump_gap();
        if i.media.borrow().is_some() && !i.rebuilding.get() {
            self.reconcile_playing(i.video.current_time());
        }
        if !i.played_since_start.get() && !i.video.paused() && i.video.ready_state() >= 3 && t >= i.play_from.get() + 1.0 {
            i.played_since_start.set(true);
            log::info!("[mse] playing since {:.1} s: ABR enabled", i.play_from.get());
        }
        i.position_ms.store(pos_ms as u64, Ordering::Relaxed);
        let (w, h) = (i.video.video_width(), i.video.video_height());
        if w > 0 && h > 0 && i.picture.get() != (w, h) {
            i.picture.set((w, h));
            (i.events)(MseEvent::VideoSize(w, h));
            if let Some(s) = self.subs_if_built() {
                s.set_picture(w, h);
            }
        }
        if let Some(s) = self.subs_if_built() {
            s.paint(pos_ms as i64);
        }
        if i.media.borrow().is_none() {
            return;
        }
        let now = now_ms();
        if now - i.last_pos_emit.get() >= 250.0 {
            i.last_pos_emit.set(now);
            let (va, aa) = self.aheads();
            let duration = i.tracks.borrow().as_ref().map(|t| t.duration).unwrap_or_default();
            self.emit(PlayerEvent::Position {
                position: Duration::from_secs_f64(t.max(0.0)),
                duration,
                buffered_ahead_secs: va.min(aa) as f32,
                bandwidth_bps: i.counters.borrow().last_bandwidth,
            });
        }
        if now - i.last_stats_emit.get() >= 1000.0 {
            i.last_stats_emit.set(now);
            self.emit(self.stats_event());
        }
    }

    /// Gap jumping (as Shaka does): when the element has not moved for
    /// 300 ms, is not seeking and its time is outside every buffered range
    /// while the next range starts within 3 s, jump into that range. Real
    /// content does not always start at 0 in both tracks (a track starting
    /// a second late leaves the intersection of the two buffered from 1.1 s
    /// with the element waiting at 0.08 forever), and splices can leave
    /// small holes.
    fn jump_gap(&self) {
        let i = &self.0;
        // Not skipped while `seeking`: a seek into a gap never completes, so
        // the element stays "seeking" exactly when a jump is needed (the
        // start of real content: buffered from 1.1 s, element waiting at 0.08).
        if i.media.borrow().is_none() || i.rebuilding.get() {
            return;
        }
        let ct = i.video.current_time();
        let now = now_ms();
        let (last, since) = i.stuck_at.get();
        if (ct - last).abs() > 0.001 {
            i.stuck_at.set((ct, now));
            return;
        }
        if now - since < 300.0 || i.video.ready_state() >= 3 {
            return;
        }
        let ranges = i.video.buffered();
        let mut next = None;
        for k in 0..ranges.length() {
            let (Ok(s), Ok(e)) = (ranges.start(k), ranges.end(k)) else { continue };
            if ct >= s && ct < e - 0.05 {
                return; // inside a range: waiting for data, not a gap
            }
            if s > ct && s - ct <= 3.0 {
                next = Some(s);
                break;
            }
        }
        if let Some(s) = next {
            let to = s + 0.01;
            log::info!("[mse] gap jump {ct:.3} → {to:.3} s");
            i.stuck_at.set((to, now));
            i.own_seek.set(Some(to));
            i.video.set_current_time(to);
        }
    }

    /// `start-end start-end …` of a SourceBuffer (debug).
    fn ranges_text(sb: &SourceBuffer) -> String {
        let Ok(r) = sb.buffered() else { return String::new() };
        (0..r.length())
            .filter_map(|k| Some(format!("{:.2}-{:.2}", r.start(k).ok()?, r.end(k).ok()?)))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn buffered_text(&self) -> (String, String) {
        let m = self.0.media.borrow();
        let Some(m) = m.as_ref() else { return (String::new(), String::new()) };
        (Self::ranges_text(&m.video.sb), m.audio.as_ref().map(|a| Self::ranges_text(&a.sb)).unwrap_or_default())
    }

    fn aheads(&self) -> (f64, f64) {
        let m = self.0.media.borrow();
        let Some(m) = m.as_ref() else { return (0.0, 0.0) };
        let v = self.ahead(&m.video.sb);
        let a = m.audio.as_ref().map(|a| self.ahead(&a.sb)).unwrap_or(v);
        (v, a)
    }

    /// Decoded / dropped frames from the element (`getVideoPlaybackQuality`,
    /// or the `webkit*FrameCount` properties on older Chromium).
    fn frame_counts(&self) -> (u64, u64) {
        let v: &JsValue = self.0.video.as_ref();
        let num = |o: &JsValue, k: &str| Reflect::get(o, &JsValue::from_str(k)).ok().and_then(|x| x.as_f64()).unwrap_or(0.0) as u64;
        if let Ok(f) = Reflect::get(v, &JsValue::from_str("getVideoPlaybackQuality")) {
            if let Some(f) = f.dyn_ref::<js_sys::Function>() {
                if let Ok(q) = f.call0(v) {
                    return (num(&q, "totalVideoFrames"), num(&q, "droppedVideoFrames"));
                }
            }
        }
        (num(v, "webkitDecodedFrameCount"), num(v, "webkitDroppedFrameCount"))
    }

    fn stats_event(&self) -> PlayerEvent {
        let i = &self.0;
        let (decoded, dropped) = self.frame_counts();
        let (va, aa) = self.aheads();
        let c = i.counters.borrow();
        let (w, h) = i.picture.get();
        let seg = i.media.borrow().as_ref().map(|m| m.video.segment).unwrap_or(0);
        PlayerEvent::Stats {
            position_ms: (self.media_time() * 1000.0) as u64,
            video_frames_decoded: decoded,
            video_frames_dropped: dropped,
            video_late_frames: 0,
            audio_underruns: 0,
            net_stall_ms: 0,
            decoder_name: "MSE <video>".to_string(),
            current_resolution: if w > 0 { Some((w, h)) } else { None },
            audio_peak_db: None,
            av_drift_ms: None,
            video_buffer_ahead_ms: (va * 1000.0) as i64,
            audio_buffer_ahead_ms: (aa * 1000.0) as i64,
            video_segment: seg,
            stall_events: c.stall_events,
            pipeline_retries: c.pipeline_retries,
            render_gap_max_ms: 0,
            judder_frames: 0,
            interval_hist: [0; 4],
            bandwidth_bps: c.last_bandwidth,
        }
    }

    // --- controls -----------------------------------------------------------

    pub fn play(&self) {
        let i = &self.0;
        i.resume_token.set(i.resume_token.get().wrapping_add(1));
        i.user_paused.set(false);
        if i.media.borrow().is_some() && !i.rebuilding.get() {
            self.play_element();
        }
    }

    pub fn pause(&self) {
        let i = &self.0;
        i.resume_token.set(i.resume_token.get().wrapping_add(1));
        i.user_paused.set(true);
        let _ = i.video.pause();
    }

    /// The element's state once playing (the platform may pause and resume
    /// it on its own); the host's intent while (re)building.
    pub fn is_paused(&self) -> bool {
        let i = &self.0;
        if i.media.borrow().is_some() && !i.rebuilding.get() && i.ready_sent.get() {
            i.video.paused()
        } else {
            i.user_paused.get()
        }
    }

    /// Resume so the current position plays `delay_ms` from now.
    pub fn resume_after(&self, delay_ms: f64) {
        let token = self.0.resume_token.get().wrapping_add(1);
        self.0.resume_token.set(token);
        let me = self.clone();
        spawn_local(async move {
            crate::rt::sleep(Duration::from_secs_f64(delay_ms.max(0.0) / 1000.0)).await;
            if me.0.resume_token.get() == token {
                me.0.user_paused.set(false);
                me.play_element();
            }
        });
    }

    pub fn seek_ms(&self, ms: f64) {
        let i = &self.0;
        i.resume_token.set(i.resume_token.get().wrapping_add(1));
        let dur = i.tracks.borrow().as_ref().map(|t| t.duration.as_secs_f64()).unwrap_or(0.0);
        let mut t = (ms / 1000.0).max(0.0);
        if dur > 1.0 {
            t = t.min(dur - 0.5);
        }
        if i.media.borrow().is_none() {
            i.opts.borrow_mut().start_position_ms = Some(t * 1000.0);
            return;
        }
        self.emit(PlayerEvent::Buffering { reason: BufferingReason::Seek });
        // The element's `seeking` handler refeeds when `t` is not buffered.
        i.video.set_current_time(t + i.shift.get());
    }

    pub fn set_volume(&self, v: f64) {
        self.0.video.set_volume(v.clamp(0.0, 1.0));
    }

    pub fn set_playback_rate(&self, rate: f64) -> bool {
        let r = rate.clamp(crate::MIN_PLAYBACK_RATE as f64, crate::MAX_PLAYBACK_RATE as f64);
        self.0.video.set_playback_rate(r);
        true
    }

    pub fn position_ms(&self) -> f64 {
        self.media_time() * 1000.0
    }

    /// The element clock on the media timeline (see `Inner::shift`).
    fn media_time(&self) -> f64 {
        (self.0.video.current_time() - self.0.shift.get()).max(0.0)
    }

    pub fn duration_ms(&self) -> f64 {
        self.0.tracks.borrow().as_ref().map(|t| t.duration.as_secs_f64() * 1000.0).unwrap_or(0.0)
    }

    /// `(position ms, advancing, rate)` of the element clock.
    pub fn clock_position(&self) -> (f64, bool, f64) {
        let v = &self.0.video;
        let advancing = !v.paused() && !v.seeking() && v.ready_state() >= 3;
        (self.position_ms(), advancing, v.playback_rate())
    }

    pub fn tracks(&self) -> Option<Tracks> {
        self.0.tracks.borrow().clone()
    }

    pub fn set_buffer_config(&self, b: BufferConfig) {
        self.0.opts.borrow_mut().buffer = b;
    }

    /// ABR back on (the default).
    pub fn select_video_auto(&self) {
        if let Some(s) = self.0.sel.borrow_mut().as_mut() {
            s.abr_auto = true;
        }
    }

    /// A fixed quality: rebuild at the current position on `repr`, ABR off.
    pub fn select_video(&self, adapt: usize, repr: usize) {
        let n = {
            let t = self.0.tracks.borrow();
            t.as_ref().and_then(|t| t.video.get(adapt)).map(|a| a.representations.len()).unwrap_or(0)
        };
        if repr >= n {
            log::warn!("[mse] select_video: no rep at {adapt}/{repr}");
            return;
        }
        if let Some(s) = self.0.sel.borrow_mut().as_mut() {
            s.video_adapt = adapt;
            s.video_cur = repr;
            s.abr_auto = false;
            if !s.video_allowed.contains(&repr) {
                s.video_allowed = (0..n).collect();
            }
        }
        self.switch_rebuild();
    }

    pub fn select_audio(&self, adapt: usize, repr: usize) {
        let ok = {
            let t = self.0.tracks.borrow();
            t.as_ref().is_some_and(|t| t.audio.get(adapt).is_some_and(|a| repr < a.representations.len()))
        };
        if !ok {
            log::warn!("[mse] select_audio: no rep at {adapt}/{repr}");
            return;
        }
        let same = self.0.sel.borrow().as_ref().is_some_and(|s| s.audio == (adapt, repr));
        if let Some(s) = self.0.sel.borrow_mut().as_mut() {
            s.audio = (adapt, repr);
        }
        if !same {
            self.switch_rebuild();
        }
    }

    /// New SourceBuffers at the current position (a codec may change).
    fn switch_rebuild(&self) {
        if self.0.media.borrow().is_none() {
            return; // still opening: the selection is picked up at start
        }
        let pos = self.media_time();
        self.emit(PlayerEvent::Buffering { reason: BufferingReason::TrackSwitch });
        let me = self.clone();
        spawn_local(async move { me.rebuild(pos).await });
    }

    pub fn select_subtitle(&self, adapt: usize, repr: usize) {
        let i = &self.0;
        let rep = {
            let t = i.tracks.borrow();
            t.as_ref().and_then(|t| t.text.get(adapt)).and_then(|a| a.representations.get(repr)).cloned()
        };
        let Some(rep) = rep else {
            log::warn!("[mse] select_subtitle: no rep at {adapt}/{repr}");
            return;
        };
        let Some(sink) = self.subs() else {
            log::warn!("[mse] subtitles need the overlay canvas");
            return;
        };
        if let Some(s) = i.sel.borrow_mut().as_mut() {
            s.text = Some((adapt, repr));
        }
        sink.clear();
        let target = i.text_target.fetch_add(1, Ordering::SeqCst) + 1;
        *i.text_active.lock().unwrap() = Some(rep.clone());
        let id = rep.id;
        let fut = crate::player::text::text_play(
            rep,
            Arc::clone(&i.text_stop_epoch),
            Arc::clone(&i.http),
            sink,
            Arc::clone(&i.text_active),
            (Arc::clone(&i.text_target), target),
            Arc::clone(&i.position_ms),
            None,
        );
        let weak = Rc::downgrade(&self.0);
        spawn_local(async move {
            if let Err(e) = fut.await {
                log::warn!("[subs] track {id} failed: {e}");
                if let Some(p) = weak.upgrade().map(MsePlayer) {
                    let (kind, detail) = match e.downcast_ref::<crate::player::text::SubtitleLoadError>() {
                        Some(s) => (s.kind.clone(), s.detail.clone()),
                        None => (PlayerErrorKind::Other, e.to_string()),
                    };
                    p.emit(PlayerEvent::SubtitleTrackFailed { representation_id: id, kind, detail });
                }
            }
        });
    }

    /// Add a host-supplied subtitle file (WebVTT, SRT, ASS/SSA — the engine's
    /// sidecar parser, charset detection included) as a text track. Returns
    /// its `(adapt, repr)` for [`select_subtitle`](Self::select_subtitle).
    /// Valid once the tracks are known (`TracksReady`).
    pub fn add_external_subtitle(&self, bytes: &[u8], options: crate::ExternalSubtitleOptions) -> Result<(usize, usize), String> {
        let parsed = crate::parsers::sidecar::parse(bytes, options.format, options.encoding.as_deref(), options.time_offset_ms)
            .map_err(|e| e.to_string())?;
        let mut t = self.0.tracks.borrow_mut();
        let t = t.as_mut().ok_or("tracks are not known yet (wait for tracks_ready)")?;
        let id = 0x7fff_0000 - t.text.len() as u32;
        log::info!("[subs] external track id={id} {:?}: {} cues ({})", parsed.format, parsed.cues.len(), parsed.encoding);
        let (_, adaptation) = crate::player::text::external_track(id, parsed, &options);
        t.text.push(adaptation);
        Ok((t.text.len() - 1, 0))
    }

    pub fn clear_subtitles(&self) {
        let i = &self.0;
        i.text_target.fetch_add(1, Ordering::SeqCst);
        *i.text_active.lock().unwrap() = None;
        if let Some(s) = i.sel.borrow_mut().as_mut() {
            s.text = None;
        }
        if let Some(s) = self.subs_if_built() {
            s.clear();
            s.paint(self.position_ms() as i64);
        }
    }

    /// Render ASS frames through `offload` (a build without the `ass-render`
    /// feature has no other way to draw them).
    pub fn set_ass_offload(&self, offload: Arc<dyn crate::renderers::subtitle::AssOffload>) {
        if let Some(s) = self.subs_if_built() {
            s.overlay.set_ass_offload(Arc::clone(&offload));
        }
        *self.0.ass_offload.borrow_mut() = Some(offload);
    }

    pub fn set_subtitle_style(&self, style: SubtitleStyle) {
        match self.subs_if_built() {
            Some(s) => crate::VideoSink::set_subtitle_style(s.as_ref(), style),
            None => self.0.pending_style.set(Some(style)),
        }
    }

    pub fn set_subtitle_safe_inset_bottom(&self, px: u32) {
        match self.subs_if_built() {
            Some(s) => s.set_safe_bottom(px),
            None => self.0.pending_inset.set(Some(px)),
        }
    }

    /// Machine-readable state for test reports: timeline shift/origin,
    /// keys given to the CDM, selection, buffer and the last slow cue
    /// rasterization.
    pub fn debug_json(&self) -> String {
        let i = &self.0;
        let (va, aa) = self.aheads();
        let (dec, drop) = self.frame_counts();
        let (vid, vw, vh, vbw, abr, aid) = {
            let t = i.tracks.borrow();
            let s = i.sel.borrow();
            match (t.as_ref(), s.as_ref()) {
                (Some(t), Some(s)) => {
                    let v = &t.video[s.video_adapt].representations[s.video_cur];
                    let a = t.audio.get(s.audio.0).and_then(|a| a.representations.get(s.audio.1)).map(|r| r.id as i64).unwrap_or(-1);
                    (v.id as i64, v.width, v.height, v.bandwidth, s.abr_auto, a)
                }
                _ => (-1, 0, 0, 0, false, -1),
            }
        };
        let (vb, ab) = self.buffered_text();
        let bake = self.subs_if_built().map(|s| s.last_bake_ms.load(Ordering::Relaxed) as f64 / 1000.0).unwrap_or(0.0);
        let c = i.counters.borrow();
        format!(
            r#"{{"mode":"{}","shiftMs":{:.3},"originMs":{:.3},"positionMs":{:.1},"videoRep":{},"videoW":{},"videoH":{},"videoBps":{},"abrAuto":{},"audioRep":{},"bufferVideoMs":{:.0},"bufferAudioMs":{:.0},"bufferedMiB":{:.2},"framesDecoded":{},"framesDropped":{},"bandwidthBps":{},"stalls":{},"retries":{},"cdmKeys":{},"lastSlowCueBakeMs":{:.1},"elementTime":{:.3},"readyState":{},"videoBuffered":"{}","audioBuffered":"{}"}}"#,
            if i.opts.borrow().decrypt_in_engine { "engine-decrypt" } else { "eme-clearkey" },
            i.shift.get() * 1000.0,
            i.origin_secs.get() * 1000.0,
            self.position_ms(),
            vid, vw, vh, vbw, abr, aid,
            va * 1000.0,
            aa * 1000.0,
            self.total_buffered_bytes() as f64 / 1_048_576.0,
            dec,
            drop,
            c.last_bandwidth,
            c.stall_events,
            c.pipeline_retries,
            i.eme_kids.borrow().len(),
            bake,
            i.video.current_time(),
            i.video.ready_state(),
            vb,
            ab
        )
    }

    /// Debug HUD lines (the MSE subset of the native HUD).
    pub fn debug_text(&self) -> String {
        let i = &self.0;
        let (va, aa) = self.aheads();
        let (dec, drop) = self.frame_counts();
        let rep = {
            let t = i.tracks.borrow();
            let s = i.sel.borrow();
            match (t.as_ref(), s.as_ref()) {
                (Some(t), Some(s)) => {
                    let v = &t.video[s.video_adapt].representations[s.video_cur];
                    format!("{}x{} {} {} kbps{}", v.width, v.height, v.codecs, v.bandwidth / 1000, if s.abr_auto { " (auto)" } else { "" })
                }
                _ => "-".into(),
            }
        };
        let c = i.counters.borrow();
        let (vb, ab) = self.buffered_text();
        format!(
            "MSE{}  pos {:.1}s  video {}\nbuffer v {:.1}s a {:.1}s  {:.1} MiB\nframes {} dropped {}  bw {} kbps  stalls {}  keys {}\nel {:.2}s rs{}  vbuf [{}]  abuf [{}]",
            if i.opts.borrow().decrypt_in_engine { " (engine decrypt)" } else { " (EME ClearKey)" },
            self.media_time(),
            rep,
            va,
            aa,
            self.total_buffered_bytes() as f64 / 1_048_576.0,
            dec,
            drop,
            c.last_bandwidth / 1000,
            c.stall_events,
            i.eme_kids.borrow().len(),
            i.video.current_time(),
            i.video.ready_state(),
            vb,
            ab
        )
    }
}

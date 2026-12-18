//! Tizen (and any browser without WebCodecs) shell: the engine's MSE output
//! ([`player::mse`]) exported through wasm-bindgen as `TizenPlayer`.
//!
//! The page owns a `<video>` and, for subtitles, a `<canvas>` stacked on it.
//! Events reach the host as the same unified JSON every other platform emits
//! (`bridge::event_to_json`), plus `tracks_ready` and `video_size`.
//!
//! Built for Chromium 56+ (Samsung 2017-2019 TVs): MVP wasm only, and nothing
//! crosses the JS boundary as a 64-bit integer (no BigInt there) — every
//! number is an `f64`.
//!
//! On non-wasm targets this crate is empty, so the workspace still builds.

#![cfg(target_arch = "wasm32")]

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use async_trait::async_trait;
use bridge::{BoxError, PreparedRequest, RequestKind};
use js_sys::{Function, Promise, Reflect};
use player::mse::{MseEvent, MseOptions, MsePlayer};
use player::{LicenseResolver, RequestInterceptor, SubtitleStyle};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;

mod alloc;
mod ass_offload;

#[wasm_bindgen(start)]
fn init() {
    console_error_panic_hook::set_once();
    let _ = console_log::init_with_level(log::Level::Trace);
    log::set_max_level(log::LevelFilter::Info);
    log::info!("[tizen] rustplayer (MSE) module loaded");
}

// --- JS helpers --------------------------------------------------------------

fn js_string(v: &JsValue) -> String {
    v.as_string()
        .or_else(|| v.dyn_ref::<js_sys::Error>().map(|e| String::from(e.message())))
        .unwrap_or_else(|| format!("{:?}", v))
}

fn get(obj: &JsValue, key: &str) -> Option<JsValue> {
    if obj.is_undefined() || obj.is_null() {
        return None;
    }
    Reflect::get(obj, &JsValue::from_str(key)).ok().filter(|v| !v.is_undefined() && !v.is_null())
}

fn get_fn(obj: &JsValue, key: &str) -> Option<Function> {
    get(obj, key).and_then(|v| v.dyn_into::<Function>().ok())
}

fn get_str(obj: &JsValue, key: &str) -> Option<String> {
    get(obj, key).and_then(|v| v.as_string()).filter(|s| !s.is_empty())
}

fn get_num(obj: &JsValue, key: &str) -> Option<f64> {
    get(obj, key).and_then(|v| v.as_f64()).filter(|v| v.is_finite())
}

fn get_bool(obj: &JsValue, key: &str) -> Option<bool> {
    get(obj, key).and_then(|v| v.as_bool())
}

async fn settle(v: JsValue) -> Result<JsValue, JsValue> {
    match v.dyn_into::<Promise>() {
        Ok(p) => JsFuture::from(p).await,
        Err(v) => Ok(v),
    }
}

fn parse_hex16(s: &str, what: &str) -> Result<[u8; 16], String> {
    let bytes = hex::decode(s.trim()).map_err(|e| format!("{what}: bad hex: {e}"))?;
    bytes.try_into().map_err(|_| format!("{what}: expected 16 bytes"))
}

/// A `!Send` local future presented as `Send` (one thread; see
/// `player::rt` on this target).
struct SendFut<T>(Pin<Box<dyn Future<Output = T>>>);
// SAFETY: wasm32 without atomics has one thread; the future never moves to
// or is polled from another.
unsafe impl<T> Send for SendFut<T> {}
impl<T> Future for SendFut<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        self.0.as_mut().poll(cx)
    }
}

fn kind_str(kind: RequestKind) -> &'static str {
    match kind {
        RequestKind::Manifest => "manifest",
        RequestKind::InitSegment => "init",
        RequestKind::Segment => "segment",
        RequestKind::License => "license",
    }
}

// --- host hooks -----------------------------------------------------------------

/// `host.intercept(url, kind) → undefined | string | {url?, headers?} |
/// {unavailable: reason}` — the per-request provider hook (link resolution,
/// auth headers). Same contract as the web shell and the Android provider.
struct JsInterceptor(JsValue);
// SAFETY: one thread (see `SendFut`).
unsafe impl Send for JsInterceptor {}
unsafe impl Sync for JsInterceptor {}

#[async_trait]
impl RequestInterceptor for JsInterceptor {
    async fn intercept(&self, url: String, kind: RequestKind) -> Result<PreparedRequest, BoxError> {
        let host = self.0.clone();
        SendFut(Box::pin(async move {
            let Some(f) = get_fn(&host, "intercept") else {
                return Ok(PreparedRequest { url, ..Default::default() });
            };
            let ret = f.call2(&host, &JsValue::from_str(&url), &JsValue::from_str(kind_str(kind))).map_err(|e| js_string(&e))?;
            let v = settle(ret).await.map_err(|e| js_string(&e))?;
            if v.is_undefined() || v.is_null() {
                return Ok(PreparedRequest { url, ..Default::default() });
            }
            if let Some(s) = v.as_string() {
                return Ok(PreparedRequest { url: s, ..Default::default() });
            }
            if let Some(reason) = get(&v, "unavailable").and_then(|r| r.as_string()) {
                return Err(Box::new(bridge::LinkUnavailable(reason)) as BoxError);
            }
            let mut prep = PreparedRequest { url: get_str(&v, "url").unwrap_or(url), ..Default::default() };
            if let Some(h) = get(&v, "headers") {
                if let Some(arr) = h.dyn_ref::<js_sys::Array>() {
                    for pair in arr.iter() {
                        let Ok(pair) = pair.dyn_into::<js_sys::Array>() else { continue };
                        if let (Some(k), Some(val)) = (pair.get(0).as_string(), pair.get(1).as_string()) {
                            prep.headers.push((k, val));
                        }
                    }
                } else if let Ok(keys) = Reflect::own_keys(&h) {
                    for k in keys.iter() {
                        let Some(name) = k.as_string() else { continue };
                        if let Some(val) = get(&h, &name).and_then(|x| x.as_string()) {
                            prep.headers.push((name, val));
                        }
                    }
                }
            }
            Ok(prep)
        }))
        .await
    }
}

/// `host.resolveKey(kidHex) → keyHex` (or a promise of it).
struct JsKeyResolver(JsValue);
// SAFETY: one thread (see `SendFut`).
unsafe impl Send for JsKeyResolver {}
unsafe impl Sync for JsKeyResolver {}

#[async_trait]
impl LicenseResolver for JsKeyResolver {
    async fn resolve(&self, kid: [u8; 16]) -> Result<[u8; 16], BoxError> {
        let host = self.0.clone();
        SendFut(Box::pin(async move {
            let f = get_fn(&host, "resolveKey").ok_or("no key for this KID: no clearKeys entry and no host.resolveKey")?;
            let ret = f.call1(&host, &JsValue::from_str(&hex::encode(kid))).map_err(|e| js_string(&e))?;
            let v = settle(ret).await.map_err(|e| js_string(&e))?;
            let s = v.as_string().ok_or("resolveKey must return a hex string")?;
            parse_hex16(&s, "resolveKey").map_err(|e| e.into())
        }))
        .await
    }
}

// --- options -----------------------------------------------------------------

fn read_buffer(b: &JsValue, base: player::BufferConfig) -> player::BufferConfig {
    let num = |k: &str| get_num(b, k).filter(|v| *v >= 0.0);
    let max_secs = num("maxSecs").map(|v| v as u32).unwrap_or(base.max_secs);
    player::BufferConfig {
        max_secs,
        min_secs: num("minSecs").map(|v| v as u32).unwrap_or(max_secs),
        max_bytes: num("maxMb").map(|v| (v * 1_048_576.0) as u64).unwrap_or(base.max_bytes),
        network_outage_secs: num("outageSecs").map(|v| v as u32).unwrap_or(base.network_outage_secs),
    }
}

fn read_options(o: &JsValue) -> MseOptions {
    let mut m = MseOptions::default();
    m.start_position_ms = get_num(o, "startPositionMs");
    m.start_fraction = get_num(o, "startFraction").map(|f| f as f32);
    m.start_paused = get_bool(o, "startPaused").unwrap_or(false);
    m.auto_select_subtitle = get_bool(o, "autoSelectSubtitle").unwrap_or(false);
    m.preferred_audio_language = get_str(o, "preferredAudioLanguage");
    m.preferred_subtitle_language = get_str(o, "preferredSubtitleLanguage");
    m.prefer_surround = get_bool(o, "audioPassthrough").unwrap_or(false);
    m.hdr = get_bool(o, "hdr").unwrap_or(false);
    m.dolby_vision = get_bool(o, "dolbyVision").unwrap_or(false);
    if let Some(b) = get(o, "buffer") {
        m.buffer = read_buffer(&b, m.buffer);
    }
    if let Some(s) = get_num(o, "backBufferSecs") {
        m.back_buffer_secs = s.max(1.0);
    }
    m.decrypt_in_engine = get_bool(o, "decryptInEngine").unwrap_or(false);
    m.no_audio = get_bool(o, "noAudio").unwrap_or(false);
    m.video_pref = get(o, "videoPref").map(|v| v.as_string().unwrap_or_else(|| format!("{}", v.as_f64().unwrap_or(0.0) as u32)));
    m.fixed_video = get_bool(o, "fixedVideo").unwrap_or(false);
    // Tizen's MSE accepts >48 kHz AAC and then fails to decode it. The UA
    // check only avoids the first failure: the engine also recovers at run
    // time (drops > 48 kHz audio on a decode error and continues).
    m.max_audio_sample_rate = match get_num(o, "maxAudioSampleRate") {
        Some(r) if r > 0.0 => Some(r as u32),
        Some(_) => None,
        None => is_tizen().then_some(48_000),
    };
    m
}

fn is_tizen() -> bool {
    web_sys::window()
        .and_then(|w| w.navigator().user_agent().ok())
        .is_some_and(|ua| ua.contains("Tizen"))
}

fn read_clear_keys(o: &JsValue) -> Result<HashMap<[u8; 16], [u8; 16]>, String> {
    let mut keys = HashMap::new();
    if let Some(ck) = get(o, "clearKeys") {
        let names = Reflect::own_keys(&ck).map_err(|e| js_string(&e))?;
        for k in names.iter() {
            let Some(kid_hex) = k.as_string() else { continue };
            let Some(key_hex) = get_str(&ck, &kid_hex) else { continue };
            keys.insert(parse_hex16(&kid_hex, "clearKeys kid")?, parse_hex16(&key_hex, "clearKeys key")?);
        }
    }
    Ok(keys)
}

/// `#RRGGBB[AA]`, a name, or an Android-style ARGB number.
fn read_color(v: &JsValue) -> Option<[u8; 4]> {
    if let Some(s) = v.as_string() {
        return SubtitleStyle::parse_color(&s);
    }
    let n = v.as_f64()? as i64 as u32;
    Some([(n >> 16) as u8, (n >> 8) as u8, n as u8, (n >> 24) as u8])
}

// --- the exported player -----------------------------------------------------

/// One player on one `<video>` (+ optional subtitle `<canvas>`).
#[wasm_bindgen]
pub struct TizenPlayer {
    player: MsePlayer,
    host: JsValue,
}

#[wasm_bindgen]
impl TizenPlayer {
    /// `host`: `{ onEvent(json), intercept?(url, kind), resolveKey?(kidHex),
    /// onStage?(name, perfNowMs) }` — `onStage` gets the start-up milestones.
    #[wasm_bindgen(constructor)]
    pub fn new(video: web_sys::HtmlVideoElement, canvas: JsValue, host: JsValue) -> TizenPlayer {
        let canvas = canvas.dyn_into::<web_sys::HtmlCanvasElement>().ok();
        let interceptor: Arc<dyn RequestInterceptor> = Arc::new(JsInterceptor(host.clone()));
        let h = host.clone();
        let events = Box::new(move |ev: MseEvent| {
            if let MseEvent::Stage(name, ms) = ev {
                // No formatting on this path (see MseEvent::Stage).
                if let Some(f) = get_fn(&h, "onStage") {
                    let _ = f.call2(&h, &JsValue::from_str(name), &JsValue::from_f64(ms));
                }
                return;
            }
            let json = match ev {
                MseEvent::Stage(..) => unreachable!(),
                MseEvent::Player(e) => bridge::event_to_json(&e),
                MseEvent::TracksReady => r#"{"type":"tracks_ready"}"#.to_string(),
                MseEvent::VideoSize(w, h) => format!(r#"{{"type":"video_size","width":{w},"height":{h}}}"#),
            };
            if let Some(f) = get_fn(&h, "onEvent") {
                if let Err(e) = f.call1(&h, &JsValue::from_str(&json)) {
                    log::warn!("[tizen] onEvent threw: {}", js_string(&e));
                }
            }
        });
        if let Some(f) = get_fn(&host, "onStage") {
            let _ = f.call2(&host, &JsValue::from_str("ctor_enter"), &JsValue::from_f64(player::rt::perf_now_ms()));
        }
        let player = MsePlayer::new(video, canvas, Some(interceptor), events);
        player.set_license_resolver(Arc::new(JsKeyResolver(host.clone())));
        // ASS renders in the second module, started on the first ASS track.
        player.set_ass_offload(Arc::new(ass_offload::TizenAssOffload::new()));
        TizenPlayer { player, host }
    }

    /// Load and play `manifest_url`. `options`: `{ startPositionMs?, startFraction?,
    /// startPaused?, autoSelectSubtitle?, preferredAudioLanguage?, preferredSubtitleLanguage?,
    /// audioPassthrough? (prefer E-AC-3/AC-3), hdr?, dolbyVision? (DV p7/8 as its HDR10 base layer), buffer?: {maxSecs, minSecs, maxMb, outageSecs},
    /// backBufferSecs?, clearKeys?: {kidHex: keyHex}, wrappedLicence?: {url, secret, secretId?},
    /// decryptInEngine? }`. Throws on a malformed key or licence secret.
    pub fn start(&self, manifest_url: String, options: JsValue) -> Result<(), JsValue> {
        let keys = read_clear_keys(&options).map_err(|e| JsValue::from_str(&e))?;
        if !keys.is_empty() {
            self.player.set_clear_keys(keys);
        }
        if let Some(wl) = get(&options, "wrappedLicence") {
            let url = get_str(&wl, "url").ok_or("wrappedLicence needs a url")?;
            let secret = get_str(&wl, "secret").ok_or("wrappedLicence needs the client secret")?;
            self.set_wrapped_licence(url, secret, get_str(&wl, "secretId"))?;
        }
        let opts = read_options(&options);
        log::info!("[tizen] start {manifest_url}");
        self.player.start(manifest_url, opts);
        Ok(())
    }

    /// Wrapped ClearKey v2 endpoint + this app version's client secret.
    #[wasm_bindgen(js_name = setWrappedLicence)]
    pub fn set_wrapped_licence(&self, url: String, secret: String, secret_id: Option<String>) -> Result<(), JsValue> {
        let client = player::wrapped_licence::LicenceClient::new(&secret, secret_id.filter(|s| !s.is_empty()))
            .map_err(|e| JsValue::from_str(&e))?;
        self.player.set_wrapped_licence(url, client);
        Ok(())
    }

    pub fn play(&self) {
        self.player.play();
    }
    pub fn pause(&self) {
        self.player.pause();
    }
    #[wasm_bindgen(js_name = isPaused)]
    pub fn is_paused(&self) -> bool {
        self.player.is_paused()
    }
    #[wasm_bindgen(js_name = seekTo)]
    pub fn seek_to(&self, position_ms: f64) {
        self.player.seek_ms(position_ms);
    }
    #[wasm_bindgen(js_name = setVolume)]
    pub fn set_volume(&self, volume: f64) {
        self.player.set_volume(volume);
    }
    #[wasm_bindgen(js_name = positionMs)]
    pub fn position_ms(&self) -> f64 {
        self.player.position_ms()
    }
    #[wasm_bindgen(js_name = durationMs)]
    pub fn duration_ms(&self) -> f64 {
        self.player.duration_ms()
    }
    #[wasm_bindgen(js_name = setPlaybackRate)]
    pub fn set_playback_rate(&self, rate: f64) -> bool {
        self.player.set_playback_rate(rate)
    }
    /// `{ positionMs, advancing, rate }`.
    #[wasm_bindgen(js_name = clockPosition)]
    pub fn clock_position(&self) -> JsValue {
        let (pos, adv, rate) = self.player.clock_position();
        let o = js_sys::Object::new();
        let _ = Reflect::set(&o, &"positionMs".into(), &pos.into());
        let _ = Reflect::set(&o, &"advancing".into(), &adv.into());
        let _ = Reflect::set(&o, &"rate".into(), &rate.into());
        o.into()
    }
    #[wasm_bindgen(js_name = resumeAfter)]
    pub fn resume_after(&self, delay_ms: f64) {
        self.player.resume_after(delay_ms);
    }
    /// Unified tracks JSON (`"{}"` until `tracks_ready`).
    #[wasm_bindgen(js_name = tracksJson)]
    pub fn tracks_json(&self) -> String {
        self.player.tracks().map(|t| bridge::tracks_to_json(&t)).unwrap_or_else(|| "{}".into())
    }
    #[wasm_bindgen(js_name = selectVideoAuto)]
    pub fn select_video_auto(&self) {
        self.player.select_video_auto();
    }
    #[wasm_bindgen(js_name = selectVideo)]
    pub fn select_video(&self, adapt: u32, repr: u32) {
        self.player.select_video(adapt as usize, repr as usize);
    }
    #[wasm_bindgen(js_name = selectAudio)]
    pub fn select_audio(&self, adapt: u32, repr: u32) {
        self.player.select_audio(adapt as usize, repr as usize);
    }
    #[wasm_bindgen(js_name = selectSubtitle)]
    pub fn select_subtitle(&self, adapt: u32, repr: u32) {
        self.player.select_subtitle(adapt as usize, repr as usize);
    }
    #[wasm_bindgen(js_name = clearSubtitles)]
    pub fn clear_subtitles(&self) {
        self.player.clear_subtitles();
    }
    /// `options.buffer` at run time.
    #[wasm_bindgen(js_name = setBufferConfig)]
    pub fn set_buffer_config(&self, buffer: JsValue) {
        self.player.set_buffer_config(read_buffer(&buffer, MseOptions::default().buffer));
    }
    /// `text` / `outline`: `"#RRGGBB[AA]"`, a name (`"yellow"`) or an ARGB
    /// number like Android's `Color`; `scale` multiplies the auto size.
    #[wasm_bindgen(js_name = setSubtitleStyle)]
    pub fn set_subtitle_style(&self, text: JsValue, outline: JsValue, scale: f64) {
        let d = SubtitleStyle::DEFAULT;
        let style = SubtitleStyle {
            text_color: read_color(&text).unwrap_or(d.text_color),
            outline_color: read_color(&outline).unwrap_or(d.outline_color),
            size_scale: if scale.is_finite() && scale > 0.0 { scale as f32 } else { 1.0 },
            ..d
        }
        .sanitised();
        self.player.set_subtitle_style(style);
    }
    /// Bottom safe inset of the subtitle area, px (TV overscan, controls).
    #[wasm_bindgen(js_name = setSubtitleSafeInsetBottom)]
    pub fn set_subtitle_safe_inset_bottom(&self, px: f64) {
        self.player.set_subtitle_safe_inset_bottom(px.max(0.0) as u32);
    }
    /// Add a subtitle file the host has (`text`: WebVTT / SRT / ASS / SSA
    /// source). `options`: `{ language?, label?, forced?, timeOffsetMs?,
    /// encoding? }`. Returns `{adapt, repr}` for `selectSubtitle`; call after
    /// `tracks_ready`.
    #[wasm_bindgen(js_name = addExternalSubtitleTrack)]
    pub fn add_external_subtitle_track(&self, text: String, options: JsValue) -> Result<JsValue, JsValue> {
        let opts = player::ExternalSubtitleOptions {
            language: get_str(&options, "language"),
            label: get_str(&options, "label"),
            encoding: get_str(&options, "encoding"),
            time_offset_ms: get_num(&options, "timeOffsetMs").unwrap_or(0.0) as i64,
            forced: get_bool(&options, "forced").unwrap_or(false),
            ..Default::default()
        };
        let (a, r) = self.player.add_external_subtitle(text.as_bytes(), opts).map_err(|e| JsValue::from_str(&e))?;
        let o = js_sys::Object::new();
        let _ = Reflect::set(&o, &"adapt".into(), &(a as f64).into());
        let _ = Reflect::set(&o, &"repr".into(), &(r as f64).into());
        Ok(o.into())
    }
    /// Machine-readable state for test reports (JSON string).
    #[wasm_bindgen(js_name = debugJson)]
    pub fn debug_json(&self) -> String {
        self.player.debug_json()
    }
    #[wasm_bindgen(js_name = debugText)]
    pub fn debug_text(&self) -> String {
        self.player.debug_text()
    }
    /// Stop and tear down. Call `free()` afterwards.
    pub fn release(&self) {
        self.player.shutdown();
        let _ = &self.host;
    }
}

/// `{grows, bytes, live, peak, census}`: `memory.grow` calls, the memory
/// size (never shrinks), bytes allocated now and at most, and live engine
/// objects (players, overlays, feeders, cached init segments, …).
#[wasm_bindgen(js_name = memoryStats)]
pub fn memory_stats() -> JsValue {
    let o = js_sys::Object::new();
    let grows = alloc::GROWS.load(std::sync::atomic::Ordering::Relaxed) as f64;
    let bytes = (core::arch::wasm32::memory_size(0) * 65536) as f64;
    let _ = Reflect::set(&o, &"grows".into(), &grows.into());
    let _ = Reflect::set(&o, &"bytes".into(), &bytes.into());
    let live = alloc::LIVE.load(std::sync::atomic::Ordering::Relaxed) as f64;
    let peak = alloc::PEAK.load(std::sync::atomic::Ordering::Relaxed) as f64;
    let _ = Reflect::set(&o, &"live".into(), &live.into());
    let _ = Reflect::set(&o, &"peak".into(), &peak.into());
    if let Ok(c) = js_sys::JSON::parse(&player::mse::census_json()) {
        let _ = Reflect::set(&o, &"census".into(), &c);
    }
    o.into()
}

#[wasm_bindgen(js_name = setLogLevel)]
pub fn set_log_level(level: &str) {
    log::set_max_level(match level {
        "error" => log::LevelFilter::Error,
        "warn" => log::LevelFilter::Warn,
        "debug" => log::LevelFilter::Debug,
        "trace" => log::LevelFilter::Trace,
        _ => log::LevelFilter::Info,
    });
}

/// The bundled test stream and its ClearKeys (`{url, clearKeys}`), as the
/// web and Android demo apps use them.
#[wasm_bindgen(js_name = testStream)]
pub fn test_stream() -> JsValue {
    let obj = js_sys::Object::new();
    let _ = Reflect::set(&obj, &"url".into(), &JsValue::from_str(bridge::TEST_MANIFEST_URL));
    let keys = js_sys::Object::new();
    for (kid, key) in bridge::test_clearkeys() {
        let _ = Reflect::set(&keys, &JsValue::from_str(&kid), &JsValue::from_str(&key));
    }
    let _ = Reflect::set(&obj, &"clearKeys".into(), &keys);
    obj.into()
}

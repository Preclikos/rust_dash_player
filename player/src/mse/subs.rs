//! Subtitles over an MSE `<video>`: the shared CPU subtitle overlay (text
//! cues and ASS, the same layout as every other platform) drawn into a 2D
//! `<canvas>` stacked on the video element.
//!
//! The canvas is redrawn only when the visible bitmap changes (a cue starts
//! or ends, an ASS animation tick), so a TV's slow main thread pays per cue,
//! not per frame.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use wasm_bindgen::{Clamped, JsCast};
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement, ImageData};

use crate::renderers::subtitle::{cue_quad, CueParent, SubtitleBitmap, SubtitleOverlay};
use crate::{DecodedVideoFrame, PhysicalSize, SubtitleStyle, VideoSink};

pub(super) struct MseSubs {
    pub(super) overlay: Arc<SubtitleOverlay>,
    canvas: HtmlCanvasElement,
    ctx: CanvasRenderingContext2d,
    /// Scratch canvas the bitmap is put into before a (scaled) drawImage.
    scratch: HtmlCanvasElement,
    scratch_ctx: CanvasRenderingContext2d,
    /// Bitmap generation on the canvas (`u64::MAX` = redraw).
    shown_gen: AtomicU64,
    /// Picture size, packed `w << 32 | h`.
    frame_size: AtomicU64,
    safe_bottom_px: AtomicU32,
    drawn: Mutex<Option<(f64, f64, f64, f64)>>,
    /// Last slow rasterization, µs (debug HUD / test report).
    pub(super) last_bake_ms: AtomicU64,
    _live: super::engine::census::Live,
}

// SAFETY: wasm32 without atomics has one thread; the JS handles are only
// ever touched from it (the same contract as `player::rt` on this target).
unsafe impl Send for MseSubs {}
unsafe impl Sync for MseSubs {}

fn ctx2d(c: &HtmlCanvasElement) -> Option<CanvasRenderingContext2d> {
    c.get_context("2d").ok().flatten().and_then(|v| v.dyn_into().ok())
}

impl MseSubs {
    pub(super) fn new(canvas: HtmlCanvasElement) -> Option<Self> {
        let ctx = ctx2d(&canvas)?;
        let doc = web_sys::window()?.document()?;
        let scratch: HtmlCanvasElement = doc.create_element("canvas").ok()?.dyn_into().ok()?;
        let scratch_ctx = ctx2d(&scratch)?;
        Some(Self {
            overlay: Arc::new(SubtitleOverlay::new_cpu()),
            canvas,
            ctx,
            scratch,
            scratch_ctx,
            shown_gen: AtomicU64::new(u64::MAX),
            frame_size: AtomicU64::new(0),
            safe_bottom_px: AtomicU32::new(0),
            drawn: Mutex::new(None),
            last_bake_ms: AtomicU64::new(0),
            _live: super::engine::census::Live::new(&super::engine::census::OVERLAYS),
        })
    }

    pub(super) fn set_safe_bottom(&self, px: u32) {
        self.safe_bottom_px.store(px, Ordering::Relaxed);
        self.invalidate();
    }

    pub(super) fn invalidate(&self) {
        self.shown_gen.store(u64::MAX, Ordering::Relaxed);
    }

    /// Picture size changed (ABR switch, first frame).
    pub(super) fn set_picture(&self, w: u32, h: u32) {
        let packed = (w as u64) << 32 | h as u64;
        if self.frame_size.swap(packed, Ordering::Relaxed) != packed {
            self.overlay.set_video_size(w, h);
            self.invalidate();
        }
    }

    /// Bring the canvas up to the bitmap active at `pts_ms`.
    pub(super) fn paint(&self, pts_ms: i64) {
        self.overlay.set_pts_ms(pts_ms);
        // Drawing buffer follows the element's CSS size (1:1 on a TV).
        let dpr = web_sys::window().map(|w| w.device_pixel_ratio()).unwrap_or(1.0).max(1.0);
        let cw = (self.canvas.client_width().max(1) as f64 * dpr).round() as u32;
        let ch = (self.canvas.client_height().max(1) as f64 * dpr).round() as u32;
        if self.canvas.width() != cw || self.canvas.height() != ch {
            self.canvas.set_width(cw);
            self.canvas.set_height(ch);
            *self.drawn.lock().unwrap() = None;
            self.invalidate();
        }
        let packed = self.frame_size.load(Ordering::Relaxed);
        let (fw, fh) = ((packed >> 32) as u32, packed as u32);
        let parent = CueParent::fit(cw, ch, fw, fh, self.safe_bottom_px.load(Ordering::Relaxed), self.overlay.anchor());
        let t0 = crate::rt::perf_now_ms();
        self.overlay.rasterize_pending(&parent);
        let bake_ms = crate::rt::perf_now_ms() - t0;
        if bake_ms > 4.0 {
            self.last_bake_ms.store((bake_ms * 1000.0) as u64, Ordering::Relaxed);
            log::debug!("[subs] rasterized a cue in {bake_ms:.1} ms (on the page thread)");
        }
        let bitmap = self
            .overlay
            .active_bitmap(&parent)
            .filter(|b| b.masks.is_none() && b.rgba.len() >= b.width as usize * b.height as usize * 4);
        let gen = bitmap.as_ref().map(|b| b.generation).unwrap_or(0);
        if self.shown_gen.load(Ordering::Relaxed) == gen {
            return;
        }
        let mut drawn = self.drawn.lock().unwrap();
        match drawn.take() {
            Some((x, y, w, h)) => self.ctx.clear_rect(x - 2.0, y - 2.0, w + 4.0, h + 4.0),
            None => self.ctx.clear_rect(0.0, 0.0, cw as f64, ch as f64),
        }
        if let Some(b) = bitmap {
            *drawn = self.draw(&b, &parent, cw, ch);
        }
        self.shown_gen.store(gen, Ordering::Relaxed);
    }

    fn draw(&self, b: &SubtitleBitmap, parent: &CueParent, cw: u32, ch: u32) -> Option<(f64, f64, f64, f64)> {
        let [cx, cy, hw, hh] = cue_quad(b, parent);
        let left = ((cx - hw + 1.0) * 0.5 * cw as f32).round() as f64;
        let top = ((1.0 - (cy + hh)) * 0.5 * ch as f32).round() as f64;
        let width = (hw * cw as f32).round().max(1.0) as f64;
        let height = (hh * ch as f32).round().max(1.0) as f64;
        // Cue bitmaps are premultiplied; ImageData wants straight alpha.
        let mut px = b.rgba[..b.width as usize * b.height as usize * 4].to_vec();
        for p in px.chunks_exact_mut(4) {
            let a = p[3] as u32;
            if a != 0 && a != 255 {
                p[0] = ((p[0] as u32 * 255 + a / 2) / a).min(255) as u8;
                p[1] = ((p[1] as u32 * 255 + a / 2) / a).min(255) as u8;
                p[2] = ((p[2] as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
        let img = ImageData::new_with_u8_clamped_array_and_sh(Clamped(&px), b.width, b.height).ok()?;
        if (width - b.width as f64).abs() < 0.5 && (height - b.height as f64).abs() < 0.5 {
            self.ctx.put_image_data(&img, left as i32, top as i32).ok()?;
        } else {
            if self.scratch.width() < b.width || self.scratch.height() < b.height {
                self.scratch.set_width(b.width.max(self.scratch.width()));
                self.scratch.set_height(b.height.max(self.scratch.height()));
            }
            self.scratch_ctx.put_image_data(&img, 0, 0).ok()?;
            self.ctx
                .draw_image_with_html_canvas_element_and_sw_and_sh_and_dx_and_dy_and_dw_and_dh(
                    &self.scratch,
                    0.0,
                    0.0,
                    b.width as f64,
                    b.height as f64,
                    left,
                    top,
                    width,
                    height,
                )
                .ok()?;
        }
        Some((left, top, width, height))
    }

    pub(super) fn clear(&self) {
        self.overlay.clear();
        self.invalidate();
    }
}

/// Only the subtitle half of the sink contract is used: there are no frames
/// to render, the `<video>` element shows them.
impl VideoSink for MseSubs {
    fn render_frame(&self, _frame: DecodedVideoFrame) -> impl std::future::Future<Output = ()> + Send + '_ {
        async {}
    }
    fn debug_output(&self) -> String {
        "MSE <video> (browser decode + present), subtitles on a 2D canvas".into()
    }
    fn resize(&self, _size: PhysicalSize<u32>) -> impl std::future::Future<Output = ()> + Send + '_ {
        async { self.invalidate() }
    }
    fn change_frame_size(&self, size: PhysicalSize<u32>) -> impl std::future::Future<Output = ()> + Send + '_ {
        async move { self.set_picture(size.width, size.height) }
    }
    fn set_subtitle_font(&self, bytes: Vec<u8>) -> Result<(), String> {
        self.overlay.set_font(bytes)
    }
    fn add_subtitle_font(&self, bytes: Vec<u8>) -> usize {
        self.overlay.add_ass_font(bytes)
    }
    fn set_subtitle_style(&self, style: SubtitleStyle) {
        self.overlay.set_style(style);
        self.invalidate();
    }
    fn queue_subtitle_cues(&self, cues: Vec<crate::parsers::vtt::VttCue>) {
        self.overlay.queue_cues(cues);
        self.invalidate();
    }
    fn clear_subtitles(&self) {
        self.clear();
    }
    fn set_subtitle_pts(&self, pts_ms: i64) {
        self.overlay.set_pts_ms(pts_ms);
    }
}

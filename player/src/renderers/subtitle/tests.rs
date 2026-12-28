use super::*;

fn cue(start_ms: i64, end_ms: i64, text: &str) -> VttCue {
    VttCue {
        start_ms,
        end_ms,
        text: text.to_string(),
        settings: String::new(),
        layout: CueLayout::DEFAULT,
        ass: None,
    }
}

/// Build an `Inner` the way `queue_cues` would, so `max_cue_span_ms`
/// stays consistent with the cue list.
pub(super) fn inner_with(cues: Vec<VttCue>) -> Inner {
    let mut sorted = cues;
    sorted.sort_by_key(|c| c.start_ms);
    let max_cue_span_ms = sorted
        .iter()
        .map(|c| c.end_ms - c.start_ms)
        .max()
        .unwrap_or(0);
    Inner {
        cues: sorted,
        current_pts_ms: 0,
        frame_ms: 0.0,
        ass_bake_ms: 0.0,
        ass_scale: 1.0,
        ass_scale_age: 0,
        ass_on_draw_thread: false,
        font: None,
        fallback: None,
        style: SubtitleStyle::DEFAULT,
        ready: Vec::new(),
        generation: 0,
        target_w: 1920,
        target_h: 1080,
        type_h: 1080,
        epoch: 0,
        wanted: WantedKey::default(),
        shutdown: false,
        max_cue_span_ms,
        ass: None,
        ass_renderer: Arc::new(Mutex::new(ass::AssRenderer::new())),
        picture_w: 1920,
        picture_h: 1080,
        ass_relayout: false,
        video_w: 0,
        video_h: 0,
        cpu_composite: false,
    }
}

/// The linear scan `active_index` replaced. The binary-searched
/// version must agree with it for every PTS, or a cue would silently
/// stop showing up.
fn linear_index(inner: &Inner, pts_ms: i64) -> Option<usize> {
    inner.cues.iter().position(|c| c.is_active(pts_ms))
}

fn assert_matches_linear(inner: &Inner, range: std::ops::Range<i64>) {
    for pts in range {
        assert_eq!(
            inner.active_index(pts),
            linear_index(inner, pts),
            "mismatch at pts={pts}ms"
        );
    }
}

#[test]
fn active_index_matches_linear_scan_on_sequential_cues() {
    let inner = inner_with(vec![
        cue(0, 2000, "first"),
        cue(2000, 4000, "second"),
        cue(5000, 7500, "third after a gap"),
        cue(7500, 9000, "fourth"),
    ]);
    // Covers before the first cue, every boundary, both gaps, and past
    // the last cue.
    assert_matches_linear(&inner, -500..10_000);
}

#[test]
fn active_index_matches_linear_scan_on_overlapping_cues() {
    // Overlapping cues are legal WebVTT: a long cue can still be on
    // screen when a later one starts. The window must not miss the
    // earlier (and therefore lower-indexed) one that is still active.
    let inner = inner_with(vec![
        cue(0, 8000, "a very long cue"),
        cue(1000, 2000, "short overlapping cue"),
        cue(3000, 4000, "another short one"),
        cue(9000, 10_000, "後"),
    ]);
    assert_matches_linear(&inner, -500..11_000);
    // First-in-start-order wins, exactly as `find` did.
    assert_eq!(inner.active_index(1500), Some(0));
}

#[test]
fn active_index_handles_backward_seek() {
    let inner = inner_with(vec![
        cue(0, 2000, "first"),
        cue(2000, 4000, "second"),
        cue(4000, 6000, "third"),
    ]);
    // No cursor state to invalidate: jumping around must be stable.
    assert_eq!(inner.active_index(5000), Some(2));
    assert_eq!(inner.active_index(1000), Some(0));
    assert_eq!(inner.active_index(5000), Some(2));
    assert_eq!(inner.active_index(3000), Some(1));
}

#[test]
fn overlapping_cues_are_shown_together_in_start_order() {
    let inner = inner_with(vec![cue(1000, 5000, "Sign"), cue(2000, 3000, "Speaker"), cue(6000, 7000, "Later")]);
    let shown = |inner: &Inner, pts| inner.shown_at(pts).map(|(t, _)| t.into_owned());
    assert_eq!(shown(&inner, 1500).as_deref(), Some("Sign"));
    assert_eq!(shown(&inner, 2500).as_deref(), Some("Sign\nSpeaker"));
    assert_eq!(shown(&inner, 4000).as_deref(), Some("Sign"));
    assert_eq!(shown(&inner, 5500), None);
    // The worker wakes when the set of active cues changes, not only the first.
    assert_ne!(inner.wanted_key(1500), inner.wanted_key(2500));
    assert_ne!(inner.wanted_key(2500), inner.wanted_key(4000));
    // At 1500 the prefetch is what shows when "Speaker" starts: both.
    let [_, prefetch] = inner.wanted_shows(1500);
    assert_eq!(prefetch.map(|(t, _)| t.into_owned()).as_deref(), Some("Sign\nSpeaker"));
}

#[test]
fn wanted_indices_prefetches_the_next_cue() {
    let inner = inner_with(vec![
        cue(0, 2000, "first"),
        cue(3000, 5000, "second"),
        cue(6000, 8000, "third"),
    ]);
    // Mid-cue: the active one plus the one that starts next.
    assert_eq!(inner.wanted_indices(1000), [Some(0), Some(1)]);
    // In the gap: nothing active, but the upcoming cue is prefetched
    // so it's ready the instant it starts.
    assert_eq!(inner.wanted_indices(2500), [None, Some(1)]);
    // Past the last cue: nothing left to bake.
    assert_eq!(inner.wanted_indices(9000), [None, None]);
    // Before anything starts.
    assert_eq!(inner.wanted_indices(-1000), [None, Some(0)]);
}

#[test]
fn note_target_tolerates_small_drift_but_drops_on_resize() {
    let mut inner = inner_with(vec![cue(0, 2000, "first")]);
    inner.ready.push(std::sync::Arc::new(SubtitleBitmap {
        rgba: vec![0; 4],
        width: 1,
        height: 1,
        generation: 1,
        line_height_px: 1,
        layout: CueLayout::DEFAULT,
        origin: None,
        scale: 1.0,
        masks: None,
        text: "first".to_string(),
        target_w: 1920,
        ass_key: None,
        ass_time_ms: 0,
    }));
    // Within 5%: keep the rasterization, a dragged window resizes by
    // a pixel at a time and re-baking each step is pure churn.
    assert!(!inner.note_target(1940, 1080, 1080));
    assert!(inner.ready_for("first", &CueLayout::DEFAULT, 1940).is_some());
    // A real resize invalidates it.
    assert!(inner.note_target(1280, 720, 720));
    assert!(inner.ready.is_empty());
}

/// Spin the real worker against a hand-built `Shared` (no GPU
/// involved) and wait for it to produce bitmaps, with a deadline so a
/// regression that parks the worker fails instead of hanging.
fn run_worker_until(
    shared: &Arc<Shared>,
    label: &str,
    done: impl Fn(&Inner) -> bool,
) {
    let deadline = crate::rt::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        {
            let inner = shared.inner.lock().unwrap();
            if done(&inner) {
                return;
            }
        }
        assert!(
            crate::rt::Instant::now() < deadline,
            "worker never reached: {label}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn spawn_worker(inner: Inner) -> (Arc<Shared>, std::thread::JoinHandle<()>) {
    let shared = Arc::new(Shared {
        inner: Mutex::new(inner),
        wake: std::sync::Condvar::new(),
    });
    let handle = {
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || raster_worker(shared))
    };
    (shared, handle)
}

fn stop_worker(shared: &Arc<Shared>, handle: std::thread::JoinHandle<()>) {
    shared.inner.lock().unwrap().shutdown = true;
    shared.wake.notify_all();
    handle.join().unwrap();
}

#[test]
fn worker_bakes_the_active_cue_and_prefetches_the_next() {
    let mut inner = inner_with(vec![
        cue(0, 2000, "first line"),
        cue(3000, 5000, "second line"),
        cue(9000, 10_000, "third line"),
    ]);
    inner.font = rasterizer::default_font().map(Arc::new);
    inner.current_pts_ms = 500;
    let (shared, handle) = spawn_worker(inner);
    shared.wake.notify_one();

    // Both the cue on screen and the one after it, without any
    // further prompting — that prefetch is what keeps a cue change
    // off the render thread.
    run_worker_until(&shared, "first two cues baked", |i| {
        i.ready_for("first line", &CueLayout::DEFAULT, 1920).is_some()
            && i.ready_for("second line", &CueLayout::DEFAULT, 1920).is_some()
    });
    {
        let inner = shared.inner.lock().unwrap();
        let bmp = inner.ready_for("first line", &CueLayout::DEFAULT, 1920).unwrap();
        assert!(bmp.width > 0 && bmp.height > 0, "cue rasterized to nothing");
        assert_eq!(bmp.rgba.len(), (bmp.width * bmp.height * 4) as usize);
        // The third cue is neither active nor next, so it must not
        // have been baked speculatively.
        assert!(inner.ready_for("third line", &CueLayout::DEFAULT, 1920).is_none());
    }
    stop_worker(&shared, handle);
}

#[test]
fn worker_follows_the_playhead_across_a_cue_boundary() {
    let mut inner = inner_with(vec![
        cue(0, 2000, "first line"),
        cue(3000, 5000, "second line"),
        cue(6000, 8000, "third line"),
    ]);
    inner.font = rasterizer::default_font().map(Arc::new);
    let (shared, handle) = spawn_worker(inner);
    shared.wake.notify_one();
    run_worker_until(&shared, "initial bake", |i| {
        i.ready_for("first line", &CueLayout::DEFAULT, 1920).is_some()
    });

    // Jump the playhead onto the second cue, the way set_pts_ms does.
    {
        let mut inner = shared.inner.lock().unwrap();
        inner.current_pts_ms = 3500;
    }
    shared.wake.notify_one();
    run_worker_until(&shared, "third cue prefetched", |i| {
        i.ready_for("third line", &CueLayout::DEFAULT, 1920).is_some()
    });
    {
        // Bounded memory: the oldest entry is evicted rather than the
        // list growing for the whole movie.
        let inner = shared.inner.lock().unwrap();
        assert!(inner.ready.len() <= READY_SLOTS);
        // The cue actually on screen must have survived the eviction.
        assert!(inner.ready_for("second line", &CueLayout::DEFAULT, 1920).is_some());
    }
    stop_worker(&shared, handle);
}

#[test]
fn worker_parks_when_there_is_no_surface_size_yet() {
    // Before the first draw the target is 0x0 and nothing can be
    // sized, so the worker must idle rather than spin or panic.
    let mut inner = inner_with(vec![cue(0, 2000, "first line")]);
    inner.font = rasterizer::default_font().map(Arc::new);
    inner.target_w = 0;
    inner.target_h = 0;
    let (shared, handle) = spawn_worker(inner);
    shared.wake.notify_one();
    std::thread::sleep(std::time::Duration::from_millis(50));
    {
        let inner = shared.inner.lock().unwrap();
        assert!(inner.ready.is_empty());
    }

    // First draw reports a size — now it has something to do.
    {
        let mut inner = shared.inner.lock().unwrap();
        inner.note_target(1280, 720, 720);
    }
    shared.wake.notify_one();
    run_worker_until(&shared, "bake after first draw", |i| {
        i.ready_for("first line", &CueLayout::DEFAULT, 1280).is_some()
    });
    stop_worker(&shared, handle);
}

#[test]
fn active_index_on_empty_list_is_none() {
    let inner = inner_with(Vec::new());
    assert_eq!(inner.active_index(0), None);
    assert_eq!(inner.active_index(1_000_000), None);
}

#[test]
fn queue_cues_keeps_max_span_current() {
    // A stale-small span would shrink the search window and hide a
    // long cue, so pushing a longer cue has to widen it.
    let mut inner = inner_with(vec![cue(0, 1000, "short")]);
    assert_eq!(inner.max_cue_span_ms, 1000);
    let long = cue(500, 20_000, "very long cue");
    inner.max_cue_span_ms = inner.max_cue_span_ms.max(long.end_ms - long.start_ms);
    inner.cues.push(long);
    inner.cues.sort_by_key(|c| c.start_ms);
    assert_eq!(inner.max_cue_span_ms, 19_500);
    assert_eq!(inner.active_index(19_000), Some(1));
}

pub(super) fn bitmap(w: u32, h: u32, lh: u32, settings: &str) -> SubtitleBitmap {
    SubtitleBitmap {
        rgba: Vec::new(),
        width: w,
        height: h,
        generation: 1,
        line_height_px: lh,
        layout: CueLayout::parse(settings),
        origin: None,
        scale: 1.0,
        masks: None,
        text: String::new(),
        target_w: 0,
        ass_key: None,
        ass_time_ms: 0,
    }
}

#[test]
fn parent_is_the_aspect_fitted_picture_minus_the_bottom_inset() {
    // 16:9 content on a 16:9 surface: the whole surface.
    let p = CueParent::fit(1920, 1080, 1920, 1080, 0, SubtitleAnchor::Picture);
    assert_eq!((p.left, p.top, p.right, p.bottom), (0.0, 0.0, 1920.0, 1080.0));
    // 2.39:1 film on 16:9: letterboxed, the parent is the picture
    // (PlayerView puts SubtitleView inside the AspectRatioFrameLayout).
    let p = CueParent::fit(1920, 1080, 2390, 1000, 0, SubtitleAnchor::Picture);
    assert_eq!((p.left, p.right), (0.0, 1920.0));
    let pic_h = (1920.0f32 / 2.39).round();
    assert!((p.top - ((1080.0 - pic_h) / 2.0).floor()).abs() <= 1.0);
    assert!((p.bottom - (p.top + pic_h)).abs() <= 1.0);
    // Pillarboxed 4:3.
    let p = CueParent::fit(1920, 1080, 640, 480, 0, SubtitleAnchor::Picture);
    assert_eq!((p.top, p.bottom), (0.0, 1080.0));
    assert_eq!(p.left, 240.0);
    assert_eq!(p.right, 1680.0);
    // The inset only raises the bottom (view padding), never below it.
    let p = CueParent::fit(1920, 1080, 1920, 1080, 100, SubtitleAnchor::Picture);
    assert_eq!(p.bottom, 980.0);
    let p = CueParent::fit(1920, 1080, 2390, 1000, 40, SubtitleAnchor::Picture);
    assert!((p.bottom - (p.top + pic_h)).abs() <= 1.0, "inset inside the bar changes nothing");
    // Unknown content size → whole target.
    assert_eq!(CueParent::fit(1280, 720, 0, 0, 0, SubtitleAnchor::Picture), CueParent::fit(1280, 720, 1280, 720, 0, SubtitleAnchor::Picture));
}

#[test]
fn screen_anchor_ignores_the_letterbox() {
    // Same widescreen film: with the default Screen anchor the box is
    // the whole surface (minus the inset), so the cue lands in the bar.
    let p = CueParent::fit(1920, 1080, 2390, 1000, 0, SubtitleAnchor::Screen);
    assert_eq!((p.left, p.top, p.right, p.bottom), (0.0, 0.0, 1920.0, 1080.0));
    let (x, y) = place_cue(400, 60, 40, &CueLayout::DEFAULT, &p);
    assert_eq!(x, 760.0);
    // 8 % of the PICTURE (803px), not of the 1080px surface. Taking it
    // from the surface left a 86px gap under the cue and pushed the block
    // up towards the picture — on a tall window far enough that a
    // three-line cue ended up back inside it.
    let pic_h = (1080.0f32 * (1920.0 / 1080.0) / 2.39).round();
    assert_eq!(pic_h, 803.0);
    assert_eq!(y, 1080.0 - 60.0 - (pic_h * BOTTOM_PADDING_FRACTION).floor());
    let p = CueParent::fit(1920, 1080, 2390, 1000, 100, SubtitleAnchor::Screen);
    assert_eq!(p.bottom, 980.0);
}

#[test]
fn text_size_tracks_the_picture_not_the_surface() {
    // 16:9 film on a nearly-portrait window — the shape that exposed this.
    // With the Screen anchor the box is the whole surface, so the cue
    // lands in the letterbox bar; but the glyphs must still scale with the
    // picture, or the block grows taller than the bar and climbs into the
    // picture it was deliberately placed below.
    let p = CueParent::fit(958, 1064, 1920, 1080, 0, SubtitleAnchor::Screen);
    assert_eq!(p.height(), 1064, "box is the surface");
    assert_eq!(p.type_height(), 539, "size comes from the picture");

    // Picture anchor: the two agree, which is ExoPlayer's geometry.
    let p = CueParent::fit(958, 1064, 1920, 1080, 0, SubtitleAnchor::Picture);
    assert_eq!(p.height(), p.type_height());

    // The inset shrinks what the size derives from, like view padding.
    let p = CueParent::fit(958, 1064, 1920, 1080, 39, SubtitleAnchor::Screen);
    assert_eq!(p.type_height(), 500);
}

#[test]
fn default_cue_sits_bottom_padding_above_the_parent_bottom_centered() {
    let p = CueParent::fit(1920, 1080, 1920, 1080, 0, SubtitleAnchor::Picture);
    let (x, y) = place_cue(400, 60, 40, &CueLayout::DEFAULT, &p);
    assert_eq!(x, 760.0);
    // textTop = parentBottom - textHeight - (int)(parentHeight * 0.08)
    assert_eq!(y, 1080.0 - 60.0 - 86.0);
    // As NDC: centered horizontally, bottom edge 8% up.
    let q = cue_quad(&bitmap(400, 60, 40, ""), &p);
    assert!((q[0]).abs() < 1e-6);
    assert!((q[1] - (-1.0 + 60.0 / 1080.0 + 2.0 * 86.0 / 1080.0)).abs() < 1e-5);
    assert!((q[2] - 400.0 / 1920.0).abs() < 1e-6);
}

#[test]
fn line_settings_place_vertically_like_subtitle_painter() {
    let p = CueParent::fit(1000, 1000, 1000, 1000, 0, SubtitleAnchor::Picture);
    // line:10% → box top at 10% (lineAnchor start).
    assert_eq!(place_cue(100, 50, 25, &CueLayout::parse("line:10%"), &p).1, 100.0);
    // ,center / ,end move the anchored edge.
    assert_eq!(place_cue(100, 50, 25, &CueLayout::parse("line:10%,center"), &p).1, 75.0);
    assert_eq!(place_cue(100, 50, 25, &CueLayout::parse("line:10%,end"), &p).1, 50.0);
    // Integer lines: 0 = top, 2 = two line heights down, -1 = flush
    // with the bottom, -2 one line height up.
    assert_eq!(place_cue(100, 50, 25, &CueLayout::parse("line:0"), &p).1, 0.0);
    assert_eq!(place_cue(100, 50, 25, &CueLayout::parse("line:2"), &p).1, 50.0);
    assert_eq!(place_cue(100, 50, 25, &CueLayout::parse("line:-1"), &p).1, 950.0);
    assert_eq!(place_cue(100, 50, 25, &CueLayout::parse("line:-2"), &p).1, 925.0);
    // Clamped into the parent: 100% with a start anchor would hang
    // below the bottom; -100 lines would poke out the top.
    assert_eq!(place_cue(100, 50, 25, &CueLayout::parse("line:100%"), &p).1, 950.0);
    assert_eq!(place_cue(100, 50, 25, &CueLayout::parse("line:-100"), &p).1, 0.0);
    // The bottom inset raises the parent bottom for `-1` and default alike.
    let p = CueParent::fit(1000, 1000, 1000, 1000, 100, SubtitleAnchor::Picture);
    assert_eq!(place_cue(100, 50, 25, &CueLayout::parse("line:-1"), &p).1, 850.0);
    assert_eq!(place_cue(100, 50, 25, &CueLayout::DEFAULT, &p).1, 900.0 - 50.0 - 72.0);
}

#[test]
fn position_and_align_place_horizontally_like_subtitle_painter() {
    let p = CueParent::fit(1000, 1000, 1000, 1000, 0, SubtitleAnchor::Picture);
    // align:left → position 0 / anchor start → flush left; right → flush right.
    assert_eq!(place_cue(200, 50, 25, &CueLayout::parse("align:left"), &p).0, 0.0);
    assert_eq!(place_cue(200, 50, 25, &CueLayout::parse("align:right"), &p).0, 800.0);
    assert_eq!(place_cue(200, 50, 25, &CueLayout::parse("align:start"), &p).0, 500.0);
    assert_eq!(place_cue(200, 50, 25, &CueLayout::parse("align:end"), &p).0, 300.0);
    // Explicit position with derived anchor (center → middle).
    assert_eq!(place_cue(200, 50, 25, &CueLayout::parse("position:30%"), &p).0, 200.0);
    // Explicit anchor.
    assert_eq!(place_cue(200, 50, 25, &CueLayout::parse("position:30%,line-left"), &p).0, 300.0);
    assert_eq!(place_cue(200, 50, 25, &CueLayout::parse("position:30%,line-right"), &p).0, 100.0);
    // Clamped into the parent on both sides.
    assert_eq!(place_cue(200, 50, 25, &CueLayout::parse("position:5%"), &p).0, 0.0);
    assert_eq!(place_cue(200, 50, 25, &CueLayout::parse("position:95%"), &p).0, 800.0);
    // Inside a pillarboxed picture the parent's own edges apply.
    let p = CueParent::fit(1920, 1080, 640, 480, 0, SubtitleAnchor::Picture);
    assert_eq!(place_cue(200, 50, 25, &CueLayout::parse("align:left"), &p).0, 240.0);
    assert_eq!(place_cue(200, 50, 25, &CueLayout::parse("align:right"), &p).0, 1480.0);
}

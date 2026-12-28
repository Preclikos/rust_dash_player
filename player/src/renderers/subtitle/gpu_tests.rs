use super::*;
use std::sync::atomic::Ordering;

const W: u32 = 1280;
const H: u32 = 720;
/// Opaque mid-gray: a light box (additive or opaque) and a dark one
/// both show up as a run of changed pixels.
const BG: [u8; 4] = [128, 128, 128, 255];

fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(fut)
}

fn device() -> Option<(Arc<wgpu::Device>, Arc<wgpu::Queue>)> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::PRIMARY,
        flags: wgpu::InstanceFlags::default(),
        memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
        backend_options: wgpu::BackendOptions::default(),
        display: None,
    });
    let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: false,
        apply_limit_buckets: false,
    }))
    .ok()?;
    let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()?;
    Some((Arc::new(device), Arc::new(queue)))
}

/// Clear to `BG`, draw the overlay, read the target back (RGBA rows).
fn frame(dev: &wgpu::Device, queue: &wgpu::Queue, overlay: &SubtitleOverlay, target: &wgpu::Texture) -> Vec<u8> {
    let view = target.create_view(&Default::default());
    let parent = CueParent::fit(W, H, W, H, 0, SubtitleAnchor::default());
    let mut enc = dev.create_command_encoder(&Default::default());
    {
        let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: None,
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: BG[0] as f64 / 255.0,
                        g: BG[1] as f64 / 255.0,
                        b: BG[2] as f64 / 255.0,
                        a: 1.0,
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        overlay.draw_into(&mut pass, &parent);
    }
    let padded = (W * 4).div_ceil(256) * 256;
    let buf = dev.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (padded * H) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    enc.copy_texture_to_buffer(
        target.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buf,
            layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(padded), rows_per_image: Some(H) },
        },
        wgpu::Extent3d { width: W, height: H, depth_or_array_layers: 1 },
    );
    queue.submit([enc.finish()]);
    let slice = buf.slice(..);
    slice.map_async(wgpu::MapMode::Read, |_| {});
    let _ = dev.poll(wgpu::PollType::wait_indefinitely());
    let data = slice.get_mapped_range().unwrap();
    let mut out = Vec::with_capacity((W * H * 4) as usize);
    for y in 0..H {
        let s = (y * padded) as usize;
        out.extend_from_slice(&data[s..s + (W * 4) as usize]);
    }
    out
}

/// Bounding box of every pixel the cue changed, and how many it changed.
fn changed(px: &[u8]) -> Option<((u32, u32, u32, u32), usize)> {
    let (mut x0, mut y0, mut x1, mut y1, mut n) = (u32::MAX, u32::MAX, 0, 0, 0);
    for (i, p) in px.chunks(4).enumerate() {
        if p[..3] != BG[..3] {
            let (x, y) = (i as u32 % W, i as u32 / W);
            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
            n += 1;
        }
    }
    (n > 0).then_some(((x0, y0, x1, y1), n))
}

#[test]
fn cue_texture_is_reused_and_nothing_but_ink_changes_the_picture() {
    let Some((dev, queue)) = device() else {
        crate::test_support::skip_without_hw("no GPU adapter");
        return;
    };
    let overlay = SubtitleOverlay::new(Arc::clone(&dev), Arc::clone(&queue), wgpu::TextureFormat::Rgba8Unorm);
    let target = dev.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d { width: W, height: H, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    // Big and tiny cues alternating: every cue changes the bitmap size,
    // and every tiny one lands in a texture that last held a big one.
    let big = "You don't touch anything.\nYou don't move anything.\nAnd you never, ever look back.";
    let texts: Vec<&str> = (0..16).map(|i| if i % 2 == 0 { big } else { "Ok." }).collect();
    let cues = texts
        .iter()
        .enumerate()
        .map(|(i, t)| VttCue {
            start_ms: i as i64 * 1000,
            end_ms: i as i64 * 1000 + 999,
            text: t.to_string(),
            settings: String::new(),
            layout: CueLayout::DEFAULT,
            ass: None,
        })
        .collect();
    overlay.queue_cues(cues);

    // Reference picture of each text from an overlay that has only ever
    // seen that one cue: no reused texture, no history.
    let reference = |text: &str| -> Vec<u8> {
        let fresh = SubtitleOverlay::new(Arc::clone(&dev), Arc::clone(&queue), wgpu::TextureFormat::Rgba8Unorm);
        fresh.queue_cues(vec![VttCue {
            start_ms: 0,
            end_ms: 999,
            text: text.to_string(),
            settings: String::new(),
            layout: CueLayout::DEFAULT,
            ass: None,
        }]);
        fresh.set_pts_ms(500);
        for _ in 0..400 {
            let px = frame(&dev, &queue, &fresh, &target);
            if changed(&px).is_some() {
                return px;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("reference for {text:?} never drawn");
    };
    let (ref_big, ref_tiny) = (reference(big), reference("Ok."));
    for (name, px) in [("big", &ref_big), ("tiny", &ref_tiny)] {
        let ((x0, y0, x1, y1), n) = changed(px).unwrap();
        let area = ((x1 - x0 + 1) * (y1 - y0 + 1)) as usize;
        // Ink (fill + shadow + antialiasing) covers well under half of
        // its own bounding box; a box behind the text covers all of it.
        assert!(n * 10 < area * 6, "{name} cue: {n} of {area} px in its box changed — a filled box, not text");
    }

    for (i, text) in texts.iter().enumerate() {
        overlay.set_pts_ms(i as i64 * 1000 + 500);
        let want = if *text == big { &ref_big } else { &ref_tiny };
        // The worker rasterizes off-thread; redraw until this cue lands.
        // With the shared texture it must land EXACTLY as a fresh overlay
        // draws it: an older, larger cue left in the texture must not
        // show through (bleed at the edge, or the whole texture sampled).
        let mut last = Vec::new();
        let mut ok = false;
        for _ in 0..400 {
            last = frame(&dev, &queue, &overlay, &target);
            if &last == want {
                ok = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        if !ok {
            let diff = last.chunks(4).zip(want.chunks(4)).filter(|(a, b)| a != b).count();
            panic!("cue {i} ({text:?}) differs from a fresh overlay's rendering in {diff} px");
        }
    }
    let allocs = overlay.texture_allocs.load(Ordering::Relaxed);
    assert!(allocs <= 2, "{allocs} cue textures allocated for {} cues — expected reuse", texts.len());
}

fn ass_cues(events: &str) -> Vec<VttCue> {
    let script = format!(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 640\nPlayResY: 360\n\n[V4+ Styles]\n\
         Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Roboto,30,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,0,0,2,20,20,20,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n{events}"
    );
    crate::parsers::sidecar::parse(script.as_bytes(), crate::parsers::sidecar::SubtitleFormat::Ass, None, 0)
        .unwrap()
        .cues
}

fn wait_frame(dev: &wgpu::Device, queue: &wgpu::Queue, overlay: &SubtitleOverlay, target: &wgpu::Texture, ok: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    let mut last = Vec::new();
    for _ in 0..400 {
        last = frame(dev, queue, overlay, target);
        if ok(&last) {
            return last;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    last
}

fn target(dev: &wgpu::Device) -> wgpu::Texture {
    dev.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d { width: W, height: H, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

#[test]
fn ass_frames_are_drawn_where_the_script_puts_them() {
    let Some((dev, queue)) = device() else {
        crate::test_support::skip_without_hw("no GPU adapter");
        return;
    };
    let overlay = SubtitleOverlay::new(Arc::clone(&dev), Arc::clone(&queue), wgpu::TextureFormat::Rgba8Unorm);
    let target = target(&dev);
    // A 100x100 square at script (100, 50) on a 640x360 script is
    // 200x200 px at (200, 100) on the 1280x720 picture.
    overlay.queue_cues(ass_cues(
        "Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\an7\\pos(100,50)\\p1}m 0 0 l 100 0 100 100 0 100\n",
    ));
    overlay.set_pts_ms(1000);
    let px = wait_frame(&dev, &queue, &overlay, &target, |p| changed(p).is_some());
    let ((x0, y0, x1, y1), n) = changed(&px).expect("the ASS frame was drawn");
    assert_eq!((x0, y0, x1, y1), (200, 100, 399, 299));
    assert_eq!(n, 200 * 200);
    let white = &px[((150 * W + 300) * 4) as usize..][..3];
    assert_eq!(white, &[255, 255, 255]);
}

#[test]
fn gpu_mask_frames_match_the_cpu_composite() {
    let Some((dev, queue)) = device() else {
        crate::test_support::skip_without_hw("no GPU adapter");
        return;
    };
    // Borders, shadows, transparency, a karaoke split (two colours from
    // one bitmap), blur, and images overlapping each other.
    let events = "Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\an5\\pos(320,150)\\bord3\\shad4\\3c&H0000FF&\\4a&H60&}{\\kf80}Karaoke {\\kf120}sweep\n\
                  Dialogue: 1,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\an5\\pos(330,160)\\1a&H80&\\blur2\\c&H00FF00&\\fs60}Overlap\n\
                  Dialogue: 2,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\an7\\pos(40,240)\\1c&HFF8000&\\1a&H40&\\p1}m 0 0 l 200 0 200 80 0 80\n";
    let cues = ass_cues(events);
    let script = cues.iter().find_map(|c| c.ass.as_ref().map(|a| Arc::clone(&a.script))).unwrap();
    let overlay = SubtitleOverlay::new(Arc::clone(&dev), Arc::clone(&queue), wgpu::TextureFormat::Rgba8Unorm);
    let target = target(&dev);
    overlay.queue_cues(cues);
    overlay.set_pts_ms(1000);
    let px = wait_frame(&dev, &queue, &overlay, &target, |p| changed(p).is_some());
    assert!(overlay.shared.inner.lock().unwrap().ready.iter().any(|b| b.masks.is_some()), "drawn as masks");

    // The same frame flattened on the CPU, over the same grey.
    let frame = ass::frame_for(&script, W, H, None, SubtitleStyle::DEFAULT.size_scale as f64);
    let imgs = ass::AssRenderer::new().render(&script, &[0, 1, 2], 1000, frame);
    let c = ass::composite(&imgs, W as i32, H as i32).unwrap();
    let mut want = vec![0u8; (W * H * 4) as usize];
    for (i, p) in want.chunks_mut(4).enumerate() {
        let (x, y) = (i as i32 % W as i32 - c.left, i as i32 / W as i32 - c.top);
        let s = if (0..c.width as i32).contains(&x) && (0..c.height as i32).contains(&y) {
            &c.rgba[((y * c.width as i32 + x) * 4) as usize..][..4]
        } else {
            &[0, 0, 0, 0][..]
        };
        for k in 0..3 {
            p[k] = (s[k] as f32 + BG[k] as f32 * (1.0 - s[3] as f32 / 255.0)).round() as u8;
        }
        p[3] = 255;
    }
    let worst = px.iter().zip(&want).map(|(a, b)| (*a as i32 - *b as i32).abs()).max().unwrap();
    let inked = want.chunks(4).filter(|p| p[..3] != BG[..3]).count();
    assert!(inked > 10_000, "the frame has ink ({inked} px)");
    assert!(worst <= 3, "GPU blend differs from the CPU composite by {worst}");
}

#[test]
fn requeued_cues_do_not_duplicate_events() {
    // A sidecar's cues come again whenever the text pipeline restarts
    // (every seek): the overlay must not hold an event twice — a
    // duplicate collided with itself and climbed up the screen frame
    // by frame.
    let cues = ass_cues(
        "Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\fad(200,200)}Bottom line\n\
         Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,Second line\n",
    );
    let mut inner = super::tests::inner_with(Vec::new());
    inner.add_cues(cues.clone());
    inner.add_cues(cues.clone());
    inner.add_cues(cues);
    assert_eq!(inner.cues.len(), 2);
    assert_eq!(inner.ass_active(1000), vec![0, 1]);
    // and the renderer keeps a duplicated event where it was placed
    let script = inner.ass.as_ref().unwrap().script.clone();
    let mut r = ass::AssRenderer::new();
    let frame = ass::frame_for(&script, 1280, 720, None, 1.0);
    let top = |imgs: &[ass::Image]| imgs.iter().map(|i| i.dst_y).min().unwrap();
    let first = top(&r.render(&script, &[0, 0, 1, 1], 300, frame));
    for t in (342..2000).step_by(42) {
        assert_eq!(top(&r.render(&script, &[0, 0, 1, 1], t, frame)), first, "moved at {t} ms");
    }
}

#[test]
fn a_typeset_script_keeps_every_event() {
    // Frame-by-frame typesetting: one event per sign per 42 ms frame.
    let events: String = (0..12_000)
        .map(|i| {
            let t = |ms: i64| format!("0:{:02}:{:02}.{:02}", ms / 60_000, ms / 1000 % 60, ms / 10 % 100);
            format!("Dialogue: 0,{},{},Default,,0,0,0,,{{\\pos(320,180)}}sign {i}\n", t(i * 42), t(i * 42 + 42))
        })
        .collect();
    let mut inner = super::tests::inner_with(Vec::new());
    inner.add_cues(ass_cues(&events));
    assert_eq!(inner.cues.len(), 12_000);
    assert_eq!(inner.ass_active(21), vec![0], "the first sign is still there");
    assert_eq!(inner.ass_active(11_999 * 42 + 1), vec![11_999]);
}

#[test]
fn animated_ass_prefetches_the_next_video_frame() {
    let mut inner = super::tests::inner_with(ass_cues("Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\fad(500,0)}Sign\n"));
    let script = inner.cues.iter().find_map(|c| c.ass.as_ref().map(|a| Arc::clone(&a.script))).unwrap();
    let animated = script.events.iter().map(event_animates).collect();
    inner.ass = Some(AssTrack { script, animated });
    inner.frame_ms = 41.7;
    let [now, next] = inner.ass_wanted(1000);
    assert_eq!(now.unwrap().key.tick, 1000);
    assert_eq!(next.unwrap().key.tick, 1042);
    // A 60 ms bake can't make the next frame: aim at the one after.
    inner.ass_bake_ms = 60.0;
    assert_eq!(inner.ass_wanted(1000)[1].as_ref().unwrap().key.tick, 1083);
}

#[test]
fn ass_render_size_is_capped_and_adapts() {
    assert_eq!(ass_render_cap(1920, 858), 1.0);
    assert_eq!(ass_render_cap(3840, 1607), 0.5);
    assert_eq!(ass_render_cap(3840, 2160), 0.5);
    let mut inner = super::tests::inner_with(Vec::new());
    inner.frame_ms = 41.7;
    // Slow bakes step the scale down to its floor ...
    inner.ass_bake_ms = 200.0;
    for _ in 0..200 {
        inner.adapt_ass_scale();
    }
    assert_eq!(inner.ass_scale, 0.5);
    // ... and fast ones back up to 1.
    inner.ass_bake_ms = 10.0;
    for _ in 0..200 {
        inner.adapt_ass_scale();
    }
    assert_eq!(inner.ass_scale, 1.0);
}

#[test]
fn a_reduced_ass_frame_is_drawn_at_picture_size() {
    let mut b = super::tests::bitmap(960, 429, 0, "");
    b.origin = Some((100.0, 50.0));
    b.scale = 2.0;
    let p = CueParent::fit(1920, 858, 1920, 858, 0, SubtitleAnchor::Picture);
    let q = cue_quad(&b, &p);
    // full picture width, centred
    assert!((q[2] - 1.0).abs() < 1e-6 && (q[0] - (100.0 + 960.0) / 960.0 + 1.0).abs() < 1e-6, "{q:?}");
}

#[test]
fn frame_by_frame_signs_are_prefetched_a_bake_ahead() {
    // A static sign re-timed every 50 ms (a new event per frame).
    let events: String = (0..40)
        .map(|i| format!("Dialogue: 0,0:00:{:02}.{:02},0:00:{:02}.{:02},Default,,0,0,0,,{{\\pos(320,{i})}}sign\n", i * 5 / 100, i * 5 % 100, (i + 1) * 5 / 100, (i + 1) * 5 % 100))
        .collect();
    let mut inner = super::tests::inner_with(Vec::new());
    inner.add_cues(ass_cues(&events));
    let [now, next] = inner.ass_wanted(1010);
    assert_eq!(next.as_ref().unwrap().time_ms, 1050, "fast bakes: the next edge");
    assert!(!inner.ass_now_superseded(now.as_ref().unwrap(), 1010));
    // 120 ms bakes: the sign on screen 150 ms from now; the current one
    // is gone before it could be baked.
    inner.ass_bake_ms = 120.0;
    let [now, next] = inner.ass_wanted(1010);
    assert_eq!(next.unwrap().time_ms, 1160);
    assert!(inner.ass_now_superseded(now.as_ref().unwrap(), 1010));
}

#[test]
fn ass_holds_the_last_frame_until_the_new_one_is_baked() {
    // An animated sign (fades in) under a line of static dialogue that
    // starts between two video frames.
    let mut inner = super::tests::inner_with(ass_cues(
        "Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\fad(500,0)}Sign\n\
         Dialogue: 0,0:00:01.01,0:00:03.00,Default,,0,0,0,,Dialogue\n",
    ));
    let script = inner.cues.iter().find_map(|c| c.ass.as_ref().map(|a| Arc::clone(&a.script))).unwrap();
    let animated = script.events.iter().map(event_animates).collect();
    inner.ass = Some(AssTrack { script, animated });
    let baked = |inner: &mut Inner, pts: i64| {
        let show = inner.ass_show(pts).unwrap();
        inner.ready.push(Arc::new(SubtitleBitmap {
            rgba: vec![0; 4],
            width: 1,
            height: 1,
            generation: show.time_ms as u64,
            line_height_px: 0,
            layout: CueLayout::DEFAULT,
            origin: Some((0.0, 0.0)),
            scale: 1.0,
            masks: None,
            text: String::new(),
            target_w: 1920,
            ass_key: Some(show.key),
            ass_time_ms: show.time_ms,
        }));
    };
    baked(&mut inner, 990);
    // A frame baked for 2 ms off stands in (the prefetch predicts the
    // next frame time from the average interval).
    assert_eq!(inner.shown_bitmap(992, 1920).unwrap().ass_time_ms, 990);
    // 1015 ms: the dialogue has started — a key nobody prefetched. The
    // sign frame from 990 stays up meanwhile.
    let held = inner.shown_bitmap(1015, 1920).expect("held frame");
    assert_eq!(held.ass_time_ms, 990);
    // Once baked, the exact frame wins.
    baked(&mut inner, 1015);
    let shown = inner.shown_bitmap(1015, 1920).unwrap();
    assert!(shown.ass_key.as_ref().unwrap().events.len() == 2);
    // Never a frame from the future (a backward seek) or from long ago.
    assert!(inner.shown_bitmap(500, 1920).is_none());
    assert!(inner.shown_bitmap(2990, 1920).is_none());
    // Nothing active: nothing drawn, held frames or not.
    assert!(inner.shown_bitmap(6000, 1920).is_none());
}

#[test]
fn animated_ass_frames_follow_the_playhead() {
    let Some((dev, queue)) = device() else {
        crate::test_support::skip_without_hw("no GPU adapter");
        return;
    };
    let overlay = SubtitleOverlay::new(Arc::clone(&dev), Arc::clone(&queue), wgpu::TextureFormat::Rgba8Unorm);
    let target = target(&dev);
    // Black to white over the first second.
    overlay.queue_cues(ass_cues(
        "Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\an7\\pos(0,0)\\c&H000000&\\t(0,1000,\\c&HFFFFFF&)\\p1}m 0 0 l 100 0 100 100 0 100\n",
    ));
    let at = |pts: i64| -> u8 {
        overlay.set_pts_ms(pts);
        // rendered for the frame's own time
        let want = (pts as f64 / 1000.0 * 255.0) as i32;
        let px = wait_frame(&dev, &queue, &overlay, &target, |p| (p[((50 * W + 50) * 4) as usize] as i32 - want).abs() <= 2);
        px[((50 * W + 50) * 4) as usize]
    };
    let a = at(100);
    let b = at(500);
    let c = at(2000);
    assert!(a < b && b < c, "{a} {b} {c}");
    assert_eq!(c, 255);
}

//! Segment preparation (init concat, CENC decrypt, mp4 parse) and the
//! decoder-feeding tasks that turn prepared segments into frames.

use super::*;

// ---------------------------------------------------------------------------
// Decoder tasks (platform-generic, communicate via channels)
// ---------------------------------------------------------------------------

/// Hand-over slot for an ABR switch that keeps the hardware decoder.
///
/// Where two decoders cannot run side by side (Android direct mode, Apple),
/// dropping OLD's decoder and building NEW's leaves a 300-400 ms hole with
/// nothing to show. So the supervisor [`request`](Self::request)s the
/// running pipeline's decoder; when that pipeline's decode task ends, the
/// decoder is parked here instead of dropped, and NEW tries
/// [`HwVideoDecoder::try_reconfigure`] on it before building a new one.
pub(super) struct DecoderHandoff {
    wanted: AtomicBool,
    /// Switch boundary (pts, us): while the decoder is wanted, the running
    /// pipeline feeds nothing at or after it. With a fresh decoder per
    /// switch, samples OLD fed past the boundary died with its codec; a kept
    /// codec would emit them ahead of NEW's first frame (same pts range
    /// twice, late frames at every switch).
    cutoff_us: std::sync::atomic::AtomicI64,
    slot: StdMutex<Option<Box<dyn HwVideoDecoder>>>,
}

impl DecoderHandoff {
    pub(super) fn new() -> Self {
        Self {
            wanted: AtomicBool::new(false),
            cutoff_us: std::sync::atomic::AtomicI64::new(i64::MAX),
            slot: StdMutex::new(None),
        }
    }

    /// The switch lands at `pts_us`: the running pipeline stops feeding there.
    pub(super) fn set_cutoff(&self, pts_us: i64) {
        self.cutoff_us.store(pts_us, Ordering::SeqCst);
    }

    /// True when a sample at `pts_us` belongs to the representation being
    /// switched to and must not reach the kept decoder.
    fn past_cutoff(&self, pts_us: i64) -> bool {
        self.wanted.load(Ordering::SeqCst) && pts_us >= self.cutoff_us.load(Ordering::SeqCst)
    }

    /// Keep the running pipeline's decoder when its decode task ends.
    pub(super) fn request(&self) {
        self.wanted.store(true, Ordering::SeqCst);
    }

    /// Stop asking and take whatever was parked. Call before building any
    /// new decoder: a parked one still holds the hardware slot.
    pub(super) fn take(&self) -> Option<Box<dyn HwVideoDecoder>> {
        self.wanted.store(false, Ordering::SeqCst);
        self.cutoff_us.store(i64::MAX, Ordering::SeqCst);
        self.slot.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// A decoder was parked: the pipeline that ran it has ended and the
    /// codec lives on for the next representation, so the frames it already
    /// delivered stay valid (a direct codec's output buffers included).
    pub(super) fn is_parked(&self) -> bool {
        self.slot.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    fn offer(&self, decoder: Box<dyn HwVideoDecoder>) -> Option<Box<dyn HwVideoDecoder>> {
        if !self.wanted.load(Ordering::SeqCst) {
            return Some(decoder);
        }
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        let old = slot.replace(decoder);
        old
    }
}

/// The decode task's decoder: parked in the [`DecoderHandoff`] when the task
/// ends while a switch asked for it, dropped otherwise. A guard, because the
/// task has many exits (stop, end of input, errors).
struct DecoderGuard {
    decoder: Option<Box<dyn HwVideoDecoder>>,
    handoff: Option<Arc<DecoderHandoff>>,
}

impl std::ops::Deref for DecoderGuard {
    type Target = Box<dyn HwVideoDecoder>;
    fn deref(&self) -> &Self::Target {
        self.decoder.as_ref().expect("decoder present until drop")
    }
}

impl std::ops::DerefMut for DecoderGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.decoder.as_mut().expect("decoder present until drop")
    }
}

impl Drop for DecoderGuard {
    fn drop(&mut self) {
        if let (Some(decoder), Some(handoff)) = (self.decoder.take(), self.handoff.as_ref()) {
            match handoff.offer(decoder) {
                None => log::info!("[dec] decoder kept for the next representation"),
                Some(unwanted) => drop(unwanted),
            }
        }
    }
}

/// A segment with its init header prepended, CENC-decrypted and mp4-parsed —
/// everything that has to happen before bytes can be fed to a decoder.
pub(super) struct PreparedSegment {
    id: usize,
    data_vec: Vec<u8>,
    sample_info: Vec<(usize, usize, i64, u64)>,
    /// Join + decrypt + parse time on the prepare thread (debug HUD).
    prepare_ms: u64,
}

pub(super) type PrepareHandle =
    crate::rt::JoinHandle<Result<PreparedSegment, Box<dyn Error + Send + Sync>>>;

/// Sample table of a prepared segment: `(offset, size, presentation time,
/// timescale)` for every sample of its first — and, in a DASH media segment,
/// only — track.
///
/// The presentation time is the composition time minus the track's edit-list
/// offset ([`edit_list_offset`]), so every track lands on the timeline the
/// `sidx` and the other tracks use.
///
/// Three call sites built this identically and a fourth built a subset of it;
/// one place to get the "no track" and parse errors right is worth more than
/// the four lines it saves each time.
pub(super) fn mp4_sample_table(
    data: &[u8],
) -> Result<Vec<(usize, usize, i64, u64)>, Box<dyn Error + Send + Sync>> {
    let mp4 = Mp4::read_bytes(data)
        .map_err(|e| -> Box<dyn Error + Send + Sync> { format!("mp4: {}", e).into() })?;
    let (_id, track) = mp4
        .tracks()
        .first_key_value()
        .ok_or_else(|| -> Box<dyn Error + Send + Sync> { "no track".into() })?;
    let edit = track
        .trak(&mp4)
        .edts
        .as_ref()
        .and_then(|e| e.elst.as_ref())
        .map_or(0, |elst| edit_list_offset(elst.version, elst.entries.iter().map(|e| e.media_time)));
    Ok(track
        .samples
        .iter()
        .map(|s| {
            (
                s.offset as usize,
                s.size as usize,
                s.decode_timestamp + signed_composition_offset(s.composition_timestamp - s.decode_timestamp)
                    - edit,
                s.timescale,
            )
        })
        .collect())
}

/// How far the track's media time runs ahead of its presentation time, in
/// media timescale ticks: the `media_time` of the first non-empty edit.
///
/// Packagers (Shaka Packager, CMAF in general) put a single such edit in the
/// init segment in two cases: video whose first sample has pts > dts (B-frame
/// reordering; tfdt is biased by the edit so the presented frames start at
/// `media_time`), and audio with encoder priming (the leading samples are
/// meant to be skipped). Ignoring it shows every sample of the track late by
/// the edit — for 24 fps HEVC with two B-frames that is 83 ms of video
/// behind audio.
///
/// Empty edits (a presentation delay, `media_time` = −1) carry no media
/// offset and are skipped; only the first media edit counts, as for every
/// fragmented track the rest of the list cannot describe fragments that do
/// not exist yet.
///
/// `media_times` are the entries' `media_time` fields as an `elst` box of
/// `version` stores them (a version-0 −1 reads as `u32::MAX`).
fn edit_list_offset(version: u8, media_times: impl IntoIterator<Item = u64>) -> i64 {
    let empty = if version == 1 { u64::MAX } else { u32::MAX as u64 };
    media_times
        .into_iter()
        .find(|&t| t != empty)
        .and_then(|t| i64::try_from(t).ok())
        .unwrap_or(0)
}

/// The sample's composition offset (pts − dts), read as the signed 32-bit
/// value it is.
///
/// re_mp4 (0.5.x) reads `trun.sample_composition_time_offset` as `u32` in both
/// box versions, but in a version-1 `trun` it is signed: encoders that keep
/// pts ≥ dts without an edit list (Dolby's DASH kits, among others) write the
/// B-frames' offsets negative. Read unsigned, −1 tick becomes +4294967295
/// ticks, every B-frame lands ~2^32 ticks in the future, and playback stalls
/// after the first few frames. No real offset is anywhere near 2^31 ticks,
/// so a value past it is a wrapped negative one.
fn signed_composition_offset(offset: i64) -> i64 {
    if offset > i32::MAX as i64 && offset <= u32::MAX as i64 {
        offset - (1i64 << 32)
    } else {
        offset
    }
}

/// Init concat + CENC decrypt + mp4 parse, on a BLOCKING thread.
///
/// Cost scales with segment SIZE, not frame count: ~17 MB/s of software AES on
/// a TV SoC, so a 14 Mbps 4K segment is ~0.7 s of pure CPU. In steady state the
/// decode loop hides that by preparing segment N+1 while it feeds N. The first
/// segment of a pipeline has nothing to hide behind — which is why an ABR swap
/// starts it during the prefetch instead, while the OLD rung is still playing.
pub(super) fn prepare_segment(
    init_data: Arc<Vec<u8>>,
    crypto: Option<TrackCrypto>,
    segment: DataSegment,
) -> PrepareHandle {
    #[cfg(not(target_arch = "wasm32"))]
    {
        crate::rt::spawn_blocking(move || prepare_blocking(&init_data, crypto.as_ref(), segment))
    }
    // Browser: no blocking pool, one thread. Same steps as a task that yields
    // to the event loop between AES slices (see
    // `decrypt_segment_in_place_cooperative`), so audio callbacks and decoder
    // output keep flowing while a segment is prepared.
    #[cfg(target_arch = "wasm32")]
    {
        crate::rt::spawn(async move {
            let t_copy = Instant::now();
            let mut data_vec = with_init(&init_data, &segment.data);
            let copy_ms = t_copy.elapsed().as_millis();
            crate::prof::SEGMENT_PREP.add(t_copy.elapsed().as_micros() as u64);
            let t_dec = Instant::now();
            decrypt_segment_in_place_cooperative(&mut data_vec, crypto.as_ref()).await?;
            let dec_ms = t_dec.elapsed().as_millis();
            let t_parse = Instant::now();
            let sample_info = mp4_sample_table(&data_vec)?;
            let parse_ms = t_parse.elapsed().as_millis();
            crate::prof::SEGMENT_PREP.add(t_parse.elapsed().as_micros() as u64);
            crate::prof::DECRYPT.add((dec_ms * 1000) as u64);
            if copy_ms + dec_ms + parse_ms > 30 {
                log::debug!(
                    "[prep] segment {} {} KiB: copy {}ms decrypt {}ms (cooperative) parse {}ms",
                    segment.id,
                    data_vec.len() / 1024,
                    copy_ms,
                    dec_ms,
                    parse_ms
                );
            }
            Ok(PreparedSegment {
                id: segment.id,
                data_vec,
                sample_info,
                prepare_ms: (copy_ms + dec_ms + parse_ms) as u64,
            })
        })
    }
}

/// The init segment followed by a media segment, in one exactly-sized buffer.
///
/// This is the one copy of a segment the pipeline makes: the mp4 parser wants
/// init + media contiguous and CENC decrypts in place, so the segment needs a
/// writable buffer of its own. Sized once, so extending it never reallocates
/// and copies the segment a second time.
fn with_init(init_data: &[u8], segment: &[u8]) -> Vec<u8> {
    let mut data = Vec::with_capacity(init_data.len() + segment.len());
    data.extend_from_slice(init_data);
    data.extend_from_slice(segment);
    data
}

/// The blocking-thread body of [`prepare_segment`] (native).
#[cfg(not(target_arch = "wasm32"))]
fn prepare_blocking(
    init_data: &[u8],
    crypto: Option<&TrackCrypto>,
    segment: DataSegment,
) -> Result<PreparedSegment, Box<dyn Error + Send + Sync>> {
    let t_copy = Instant::now();
    let mut data_vec = with_init(init_data, &segment.data);
    let copy_ms = t_copy.elapsed().as_millis();
    let t_dec = Instant::now();
    decrypt_segment_in_place(&mut data_vec, crypto)?;
    let dec_ms = t_dec.elapsed().as_millis();
    let t_parse = Instant::now();
    let sample_info = mp4_sample_table(&data_vec)?;
    let parse_ms = t_parse.elapsed().as_millis();
    // Debug log: where a slow segment preparation goes (copy, decrypt,
    // sample-table parse), per segment size.
    if copy_ms + dec_ms + parse_ms > super::net_io::SLOW_PREPARE_LOG_MS {
        log::debug!(
            "[prep] segment {} {} KiB: copy {}ms decrypt {}ms parse {}ms",
            segment.id,
            data_vec.len() / 1024,
            copy_ms,
            dec_ms,
            parse_ms
        );
    }
    Ok(PreparedSegment {
        id: segment.id,
        data_vec,
        sample_info,
        prepare_ms: (copy_ms + dec_ms + parse_ms) as u64,
    })
}

/// Upper bound on the time the decode loops spend waiting for a
/// callback-driven decoder to catch up (see `breathe!`), so a decoder that
/// produces nothing for a stretch of input (codec priming, a dropped frame)
/// cannot wedge the loop. Wall time, not turns: an idle event loop turns in
/// well under a millisecond, and a WebCodecs decoder's first output after
/// configure takes longer than a few hundred of those.
const MAX_BREATHE: Duration = Duration::from_millis(1500);

/// Cap on the end-of-stream drain wait. Kept under the sync loops' 300 ms
/// "no frame" starvation heuristic: a codec flush normally completes in a
/// few ms, and a tail that takes longer than this is not worth a spurious
/// Buffering(Stall) (which also parks the audio sink) right before EndOfStream.
const MAX_DRAIN: Duration = Duration::from_millis(250);

/// Backpressure for callback-driven decoders (WebCodecs): while the decoder
/// reports more input in flight than it wants, give the host event loop
/// turns — that is when it delivers output. Native decoders never ask
/// (output is pulled from the codec synchronously), so this costs them one
/// boolean per sample.
///
/// Only a real wait fixes the browser: a single turn per sample let the loop
/// run ~1000 AUs/s ahead of the decoder, and a WebCodecs decoder flooded like
/// that stops delivering output. A macro (not an async fn taking `&decoder`)
/// so no borrow of the `dyn` decoder is held across the await — the
/// decoder traits are `Send`, not `Sync`.
macro_rules! breathe {
    ($decoder:expr, $stop_flag:expr) => {
        breathe!($decoder, $stop_flag, MAX_BREATHE)
    };
    ($decoder:expr, $stop_flag:expr, $cap:expr) => {{
        let started = Instant::now();
        let mut turns = 0u32;
        while $decoder.wants_event_loop() && !$stop_flag.load(Ordering::Relaxed) {
            if started.elapsed() >= $cap {
                log::debug!(
                    "[dec] decoder still busy after {} event-loop turns / {}ms; feeding anyway",
                    turns,
                    started.elapsed().as_millis()
                );
                break;
            }
            // Wait for the decoder to actually deliver something, rather
            // than bouncing the event loop and asking again. The bounce has no
            // delay by design, so on a decoder that stays full — which is the
            // steady state while the pipeline feeds ahead — this loop ran flat
            // out and cost a whole core. Measured on a 720p stream: one
            // renderer thread at 0.99 of a core, of which the engine's own
            // timed work was 1.2%; the rest was this.
            //
            // The timeout keeps the old behaviour's safety: a decoder that
            // silently stops delivering still gets re-checked rather than
            // parking here until MAX_BREATHE.
            match $decoder.output_ready() {
                Some(ready) => {
                    let _ = crate::rt::timeout(
                        std::time::Duration::from_millis(50),
                        ready.notified(),
                    )
                    .await;
                }
                None => crate::rt::cooperative_yield().await,
            }
            turns += 1;
        }
    }};
}

/// `e` from `op` on `decoder`, with the decoder's own account of itself
/// ([`HwVideoDecoder::error_context`]) so the error that reaches the host
/// says which codec, at what picture, after how many frames.
pub(super) fn decoder_error(
    decoder: &dyn HwVideoDecoder,
    op: &str,
    e: Box<dyn Error + Send + Sync>,
) -> Box<dyn Error + Send + Sync> {
    let ctx = decoder.error_context();
    if ctx.is_empty() {
        format!("{op} ({}): {e}", decoder.name()).into()
    } else {
        format!("{op} ({}, {ctx}): {e}", decoder.name()).into()
    }
}

/// Pause between two offers of a sample the decoder has no room for.
const INPUT_RETRY: std::time::Duration = std::time::Duration::from_millis(2);

pub(super) async fn video_decoder_task(
    mut receiver: Receiver<DataSegment>,
    sender: Sender<DecodedVideoFrame>,
    decoder: Box<dyn HwVideoDecoder>,
    // Where the decoder goes when the task ends during an ABR switch that
    // keeps it (see [`DecoderHandoff`]).
    handoff: Option<Arc<DecoderHandoff>>,
    init_data: Vec<u8>,
    video_ready: Arc<Notify>,
    track_crypto: Option<TrackCrypto>,
    stats: Arc<StatsState>,
    // Local stop signal so the supervisor can abort the decoder MID-QUEUE
    // on an ABR swap. Without this, decoder_task drains every segment
    // already in download_rx before exiting — at 1× consumption that's
    // up to `segments_in_flight` × segment_duration ≈ 24 s of OLD content
    // playing after the swap request, then a PTS jump back to NEW's
    // start. Reacting to stop here cuts the swap-to-NEW-frame latency
    // to one in-flight segment + the few frames already buffered in
    // `sender`.
    stop_flag: Arc<AtomicBool>,
    // `Some(..)` on an ABR-swap pipeline: trims NEW's overlap with OLD's tail
    // (frames at/below `skip_below_pts_us`) so the splice is forward-contiguous,
    // and stamps the first-frame-after-teardown timing log. `None` initially.
    splice: Option<SwapSplice>,
    // First segment whose decrypt+parse was started ahead of time (see
    // `prepare_segment`). `None` outside an ABR swap.
    first_prepared: Option<PrepareHandle>,
    // See [`VideoPrefetch::feed_end`](super::pipeline::VideoPrefetch).
    feed_end: Arc<AtomicUsize>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut decoder = DecoderGuard {
        decoder: Some(decoder),
        handoff,
    };
    let mut first_frame_signaled = false;

    // Reorder buffer to fix two sources of non-monotonic PTS:
    //   1. HEVC B-frames: hardware decoders may output in decode order, not
    //      display order, so composition timestamps are non-monotonic.
    //   2. Segment boundaries: the last N frames of segment K may arrive from
    //      the MediaCodec pipeline *after* the first frames of segment K+1,
    //      causing PTS to jump backward every ~4 seconds.
    // We always emit the lowest-PTS frame from the buffer. video_ready fires
    // on the first send so start_time is calibrated to when frames are
    // actually available (avoids a timing hole at startup).
    // Direct mode: none. MediaCodec hands out buffers in presentation order
    // (it reorders B-frames itself), and every frame held here is a codec
    // output buffer the decoder cannot reuse. On Amlogic (Mi TV Stick) the
    // codec has 13 output buffers and needs 8 for decoding; with this window
    // at 2 plus the frame channel and the frames queued in SurfaceFlinger we
    // held 9-10 and decoding fell to 5-8 fps (VDA "CLIENT[10]").
    let reorder_depth: usize = if decoder.is_direct() { 0 } else { 4 };
    let mut reorder_buf: Vec<DecodedVideoFrame> = Vec::with_capacity(reorder_depth + 1);

    // Segment preparation (init concat + CENC decrypt + mp4 parse) runs on
    // a BLOCKING thread, overlapped with feeding the previous segment.
    // Software AES on 32-bit devices costs ~0.5 s per 4K segment — done
    // inline (the old shape) that was a guaranteed codec starvation +
    // LATE drain at every segment boundary; overlapped it disappears into
    // the ~6 s feed window of the segment before it.
    let init_data = Arc::new(init_data);
    let prepare = {
        let init_data = Arc::clone(&init_data);
        let crypto = track_crypto.clone();
        move |segment: DataSegment| prepare_segment(Arc::clone(&init_data), crypto.clone(), segment)
    };

    // Normally None — but an ABR swap hands over the first segment already
    // being prepared (started while the OLD rung still played), which is the
    // difference between the new rung's first frame landing inside OLD's frame
    // cushion and landing ~0.7 s after it ran dry.
    let mut pending_prepare: Option<PrepareHandle> = first_prepared;
    // Why the feed loop ended and the last segment it fed (end trace).
    let end: &str;
    let mut last_segment: Option<usize> = None;
    loop {
        let boundary_t0 = Instant::now();
        let prepared = match pending_prepare.take() {
            // Steady state: the next segment was prepared while the
            // previous one fed — this await is ~0.
            Some(handle) => handle
                .await
                .map_err(|e| -> Box<dyn Error + Send + Sync> {
                    format!("prepare task: {}", e).into()
                })??,
            // Startup / buffer-dry case: wait for a download, prepare it
            // (nothing to overlap with).
            None => {
                let Some(segment) = receiver.recv().await else {
                    end = "segment channel closed";
                    break;
                };
                if stop_flag.load(Ordering::Relaxed) {
                    log::debug!("[dec] stop signal received between segments; aborting drain");
                    end = "stop flag between segments";
                    break;
                }
                prepare(segment)
                    .await
                    .map_err(|e| -> Box<dyn Error + Send + Sync> {
                        format!("prepare task: {}", e).into()
                    })??
            }
        };
        if stop_flag.load(Ordering::Relaxed) {
            end = "stop flag after prepare";
            break;
        }
        // Kick off the NEXT segment's preparation before feeding this one
        // when it is already downloaded (the sample loop below catches one
        // that arrives later).
        if let Ok(next) = receiver.try_recv() {
            pending_prepare = Some(prepare(next));
        }
        let boundary_ms = boundary_t0.elapsed().as_millis();
        stats
            .debug
            .track(crate::debug::Track::Video)
            .last_prepare_ms
            .store(prepared.prepare_ms, Ordering::Relaxed);
        if boundary_ms > 50 {
            log::info!(
                "[dec] segment {} boundary stall {}ms ({} samples, {} KiB)",
                prepared.id, boundary_ms,
                prepared.sample_info.len(), prepared.data_vec.len() / 1024
            );
            stats.debug.boundary_stalls.fetch_add(1, Ordering::Relaxed);
            stats.debug.boundary_stall_last_ms.store(boundary_ms as u64, Ordering::Relaxed);
            stats.debug.log(
                "decode",
                format!(
                    "segment {} boundary stall {} ms (prepare {} ms, {} KiB)",
                    prepared.id,
                    boundary_ms,
                    prepared.prepare_ms,
                    prepared.data_vec.len() / 1024
                ),
            );
        }
        // A warm ABR handoff lands here: NEW feeds this segment. Unlike the
        // kept-decoder cut below, OLD ends like at end of input, so the frames
        // it still holds (all before the boundary) reach the screen.
        if prepared.id >= feed_end.load(Ordering::Relaxed) {
            log::debug!("[dec] segment {} is the next representation's; ending the feed", prepared.id);
            end = "feed end (warm handoff)";
            break;
        }
        log::debug!("[dec] consuming video segment: {}", prepared.id);
        last_segment = Some(prepared.id);
        stats.diag_video_seg.fetch_add(1, Ordering::Relaxed);
        stats.video_segment_id.store(prepared.id as u64, Ordering::Relaxed);
        let data_vec = prepared.data_vec;
        let sample_info = prepared.sample_info;

        // An ABR switch that keeps this decoder lands at this segment: it is
        // the next representation's to feed. Checked per SEGMENT, by its
        // first (IDR) sample: in decode order a segment's last P-frame can
        // carry a pts past the boundary while the B-frames after it are
        // still before it, and a per-sample cut lost those frames.
        if let Some((_, _, ts, ts_scale)) = sample_info.first() {
            let first_pts_us = if *ts_scale > 0 { ts * 1_000_000 / *ts_scale as i64 } else { 0 };
            if decoder.handoff.as_ref().is_some_and(|h| h.past_cutoff(first_pts_us)) {
                // Out through the end-of-input path: the frames already
                // decoded (the reorder buffer holds ~4, ~170 ms) still go to
                // the screen before the decoder is handed over. Dropped here,
                // the picture stood still for them at every such switch and
                // the host showed buffering (Google TV Streamer).
                log::debug!(
                    "[dec] segment {} starts at the switch boundary ({}ms); handing the decoder over",
                    prepared.id,
                    first_pts_us / 1000
                );
                end = "switch cutoff (decoder handoff)";
                break;
            }
        }

        let mut first_pts_us: Option<i64> = None;
        let mut last_pts_us: i64 = 0;
        for (offset, size, ts, ts_scale) in sample_info {
            // Check stop_flag INSIDE the segment-processing loop too.
            // Without this, an ABR swap fired mid-segment would wait for
            // the current segment's frames to finish pacing through the
            // 8-slot frame_sender at 1× (~6 s for a 144-frame segment),
            // and only then notice the supervisor's stop signal. That's
            // the "60 s before ABR takes effect" the user reported.
            // Bailing mid-segment loses the rest of this segment but
            // keeps the swap responsive.
            if stop_flag.load(Ordering::Relaxed) {
                log::debug!("[dec] stop signal received mid-segment; aborting drain");
                log_decode_end(&stats, "stop flag mid-segment", last_segment);
                return Ok(());
            }
            // Nothing was queued at the boundary (thin buffer): start the next
            // segment's preparation the moment its download lands, instead of
            // at the next boundary, where it ran inline (~0.7 s of software
            // AES on a TV SoC) exactly when the buffer was already thin.
            if pending_prepare.is_none() {
                if let Ok(next) = receiver.try_recv() {
                    pending_prepare = Some(prepare(next));
                }
            }
            if offset + size > data_vec.len() {
                continue;
            }
            let sample_data = &data_vec[offset..offset + size];
            let pts_us = if ts_scale > 0 { ts * 1_000_000 / ts_scale as i64 } else { 0 };
            if first_pts_us.is_none() { first_pts_us = Some(pts_us); }
            last_pts_us = pts_us;

            // Drain the frames the codec ALREADY has ready BEFORE feeding it
            // more input. A direct MediaCodec whose output buffers are all
            // dequeued-but-undrained refuses new input — submit() then spins on
            // a full codec while the very frames that would free it sit waiting
            // to be pulled, so the old feed-then-drain order deadlocked once the
            // pool filled (#23 backpressure variant: produced>0, dequeue_input
            // stall forever, video starves). Draining first keeps the codec's
            // output pool flowing so submit doesn't wedge.
            //
            // The same holds while the codec refuses the sample: frames it
            // finishes in the meantime must keep coming out, or a small output
            // pool (4K on Amlogic/MediaTek TVs) fills up with frames nobody
            // pulls and the codec never takes input again.
            loop {
                if !drain_video_decoder(
                    &mut decoder,
                    &mut reorder_buf,
                    reorder_depth,
                    &splice,
                    &mut first_frame_signaled,
                    &video_ready,
                    &stats,
                    &sender,
                    &stop_flag,
                )
                .await?
                {
                    log_decode_end(&stats, "frame channel closed or stop (drain)", last_segment);
                    return Ok(());
                }
                let taken = {
                    let _p = crate::prof::Timer::new(&crate::prof::VIDEO_SUBMIT);
                    decoder.try_submit(sample_data, pts_us)
                };
                match taken {
                    Ok(true) => break,
                    Ok(false) => {}
                    Err(e) => return Err(decoder_error(&**decoder, "decoder submit", e)),
                }
                crate::rt::sleep(INPUT_RETRY).await;
                if stop_flag.load(Ordering::Relaxed) {
                    log_decode_end(&stats, "stop flag while the decoder was full", last_segment);
                    return Ok(());
                }
            }
            breathe!(decoder, stop_flag);
        }
        if let Some(first) = first_pts_us {
            log::debug!("[dec] seg done: pts {}..{}ms", first / 1000, last_pts_us / 1000);
        }
    }

    log_decode_end(&stats, end, last_segment);
    // End of input: let the codec emit what it still holds. A callback-driven
    // decoder needs event-loop turns for that (native ones are pulled below).
    decoder.signal_end_of_stream();
    breathe!(decoder, stop_flag, MAX_DRAIN);

    // Final drain: with drain-before-submit, the last submitted sample's output
    // is still inside the codec — pull it before the reorder flush so the tail
    // frames aren't lost.
    if !drain_video_decoder(
        &mut decoder,
        &mut reorder_buf,
        reorder_depth,
        &splice,
        &mut first_frame_signaled,
        &video_ready,
        &stats,
        &sender,
        &stop_flag,
    )
    .await?
    {
        return Ok(());
    }

    // Flush remaining frames in PTS order.
    reorder_buf.sort_by_key(|f| f.pts_us);
    let discard_below = stats.video_discard_below_us.load(Ordering::Relaxed);
    for frame in reorder_buf.drain(..) {
        if let Some(sp) = &splice {
            if frame.pts_us <= sp.skip_below_pts_us {
                continue;
            }
        }
        if !first_frame_signaled && discard_below > 0 && frame.pts_us < discard_below {
            continue;
        }
        if !first_frame_signaled {
            video_ready.notify_one();
            first_frame_signaled = true;
        }
        if sender.send(frame).await.is_err() {
            return Ok(());
        }
    }
    // A seek past the last frame drops everything: still release av_sync's
    // first-frame wait, or the pipeline would sit there instead of ending.
    if !first_frame_signaled {
        video_ready.notify_one();
    }

    Ok(())
}

/// Records why the video decode task stopped feeding (see the premature-end
/// report in av_sync).
fn log_decode_end(stats: &StatsState, reason: &str, last_segment: Option<usize>) {
    let seg = last_segment.map(|s| s.to_string()).unwrap_or_else(|| "none".into());
    stats.debug.log("end", format!("video decode ended: {reason} (last seg {seg})"));
}

/// Pull every frame the video decoder currently has ready into the reorder
/// buffer and forward the lowest-PTS ones downstream. MUST run before each
/// `submit()` in the decode loop (direct mode): a MediaCodec whose output
/// buffers are all dequeued-but-undrained refuses new input, so feeding before
/// draining deadlocks. Returns `false` when the pipeline should stop (the
/// frame channel closed, or a teardown was signalled mid-send).
pub(super) async fn drain_video_decoder(
    decoder: &mut Box<dyn HwVideoDecoder>,
    reorder_buf: &mut Vec<DecodedVideoFrame>,
    reorder_depth: usize,
    splice: &Option<SwapSplice>,
    first_frame_signaled: &mut bool,
    video_ready: &Arc<Notify>,
    stats: &Arc<StatsState>,
    sender: &Sender<DecodedVideoFrame>,
    stop_flag: &Arc<AtomicBool>,
) -> Result<bool, Box<dyn Error + Send + Sync>> {
    let _p = crate::prof::Timer::new(&crate::prof::VIDEO_DRAIN);
    loop {
        let received = match decoder.try_recv() {
            Ok(r) => r,
            Err(e) => return Err(decoder_error(&**decoder, "decoder output", e)),
        };
        match received {
            Some(frame) => {
                // Track the high-water-mark of decoded PTS so av_sync can
                // publish `buffered_ahead_secs` (reorder-buffered frames are
                // already decoded and render shortly).
                let pts_ms = frame.pts_us / 1000;
                stats.last_decoded_pts_ms.fetch_max(pts_ms, Ordering::Relaxed);
                reorder_buf.push(frame);
                // Startup fast-path: emit the very first frame as soon as it
                // is decoded instead of waiting for the reorder buffer to fill
                // (reorder_depth + 1 frames). At a cold start / post-seek the
                // first decoded frame is the segment-start IDR keyframe — the
                // lowest PTS in its GOP — so emitting it early can't reorder
                // ahead of an earlier frame. This is exactly the wait that
                // gates time-to-first-frame (video_ready → av_sync). Restricted
                // to `splice.is_none()`: an ABR swap mid-play needs the full
                // reorder discipline (its first kept frame is mid-GOP, not an
                // IDR) and doesn't show startup latency anyway.
                // Seek pre-roll (frames before the target) is dropped here, in
                // the decoder, instead of by the sync loop: the decoder can then
                // run ahead to the target while the pipeline is still starting
                // (a passthrough track takes 1-2 s to begin playing), and
                // `video_ready` fires on the first frame that will really be
                // shown. Discarded in the sync loop instead, after the audio
                // clock has started, the first picture comes 300-700 ms late
                // and the LATE drain throws frames away. While dropping,
                // the start fast-path is off: the first kept frame is mid-GOP.
                let discard_below = stats.video_discard_below_us.load(Ordering::Relaxed);
                let discarding = discard_below > 0 && !*first_frame_signaled;
                let ready = if !*first_frame_signaled && splice.is_none() && !discarding {
                    !reorder_buf.is_empty()
                } else {
                    reorder_buf.len() > reorder_depth
                };
                if ready {
                    let min_idx = reorder_buf
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, f)| f.pts_us)
                        .map(|(i, _)| i)
                        .unwrap();
                    let to_send = reorder_buf.swap_remove(min_idx);
                    if discarding && to_send.pts_us < discard_below {
                        // Dropping the frame hands its buffer back to the codec.
                        continue;
                    }
                    // ABR splice trim: drop NEW frames at/below the PTS OLD last
                    // rendered so NEW joins forward-contiguous (no rewind, no
                    // future-PTS frame av_sync would sit waiting for).
                    if let Some(sp) = splice {
                        if to_send.pts_us <= sp.skip_below_pts_us {
                            continue;
                        }
                    }
                    if !*first_frame_signaled {
                        video_ready.notify_one();
                        *first_frame_signaled = true;
                        if let Some(sp) = splice {
                            log::info!(
                                "[abr] NEW first frame {}ms after OLD teardown (pts={}ms)",
                                sp.started.elapsed().as_millis(),
                                to_send.pts_us / 1000
                            );
                            stats.debug.log(
                                "abr",
                                format!("new rung's first frame {} ms after the old one ended", sp.started.elapsed().as_millis()),
                            );
                        }
                    }
                    if sender.send(to_send).await.is_err() {
                        return Ok(false);
                    }
                    if stop_flag.load(Ordering::Relaxed) {
                        log::debug!("[dec] stop signal received after send; aborting");
                        return Ok(false);
                    }
                }
            }
            None => break,
        }
    }
    Ok(true)
}

pub(super) async fn audio_decoder_task(
    mut receiver: Receiver<DataSegment>,
    sender: Sender<DecodedAudioFrame>,
    mut decoder: Box<dyn AudioDecoder>,
    init_data: Vec<u8>,
    audio_ready: Arc<Notify>,
    track_crypto: Option<TrackCrypto>,
    stats: Arc<StatsState>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Mirror the video pattern: fire audio_ready only once we've
    // actually produced + queued a real PCM frame, not on the first
    // submit. Firing too early made av_sync_handler set start_time
    // before any audio was in cpal's queue, so the speaker only
    // started hearing real samples 20-200 ms after video began
    // rendering — perceived as constant audio lag.
    let mut first_audio_signaled = false;
    // The audio task has no local stop signal (it ends when its input
    // channel closes); the breathing wait only needs something to poll.
    let stop_flag = Arc::new(AtomicBool::new(false));
    while let Some(segment) = receiver.recv().await {
        log::debug!("[dec] consuming audio segment: {}", segment.id);
        stats.diag_audio_seg.fetch_add(1, Ordering::Relaxed);

        // block_in_place: CENC decrypt of a whole segment is heavy CPU work
        // (~100+ ms of software AES on 32-bit TV SoCs) — run inline on a
        // runtime worker it stalls every other task scheduled there. The same
        // rule as the video path (which offloads via spawn_blocking) and the
        // MediaCodec calls below: BLOCKING WORK MUST NOT OCCUPY A RUNTIME
        // WORKER, or the reactive tasks (vsync pacing, audio feed, timers)
        // starve and playback degrades to a ~1 fps convoy.
        #[cfg(not(target_arch = "wasm32"))]
        let (data_vec, sample_info) = crate::rt::block_in_place(
            || -> Result<(Vec<u8>, Vec<(usize, usize, i64, u64)>), Box<dyn Error + Send + Sync>> {
                let mut data_vec = with_init(&init_data, &segment.data);
                decrypt_segment_in_place(&mut data_vec, track_crypto.as_ref())?;

                let sample_info = mp4_sample_table(&data_vec)?;
                Ok((data_vec, sample_info))
            },
        )?;
        // Browser: the same cooperative path as video — WebCrypto when the
        // key is platform-held (wrapped licence) or the segment is large,
        // sliced software AES otherwise. There is no blocking pool here.
        #[cfg(target_arch = "wasm32")]
        let (data_vec, sample_info) = {
            let mut data_vec = with_init(&init_data, &segment.data);
            decrypt_segment_in_place_cooperative(&mut data_vec, track_crypto.as_ref()).await?;
            let sample_info = mp4_sample_table(&data_vec)?;
            (data_vec, sample_info)
        };

        for (offset, size, ts, ts_scale) in sample_info {
            if offset + size > data_vec.len() {
                continue;
            }
            let sample_data = &data_vec[offset..offset + size];
            let pts_us = if ts_scale > 0 { ts * 1_000_000 / ts_scale as i64 } else { 0 };

            {
                let _p = crate::prof::Timer::new(&crate::prof::AUDIO_SUBMIT);
                decoder.submit(sample_data, pts_us)?;
            }
            breathe!(decoder, stop_flag);

            loop {
                match decoder.try_recv()? {
                    Some(frame) => {
                        let pts_ms = frame.pts_ms;
                        stats
                            .audio_last_decoded_pts_ms
                            .fetch_max(pts_ms, Ordering::Relaxed);
                        if sender.send(frame).await.is_err() {
                            return Ok(());
                        }
                        stats.diag_audio_dec.fetch_add(1, Ordering::Relaxed);
                        if !first_audio_signaled {
                            audio_ready.notify_one();
                            first_audio_signaled = true;
                        }
                    }
                    None => break,
                }
            }
        }
    }

    // End of input: emit the tail the decoder still holds (see the video task).
    decoder.signal_end_of_stream();
    breathe!(decoder, stop_flag, MAX_DRAIN);
    while let Some(frame) = decoder.try_recv()? {
        stats
            .audio_last_decoded_pts_ms
            .fetch_max(frame.pts_ms, Ordering::Relaxed);
        if sender.send(frame).await.is_err() {
            return Ok(());
        }
        stats.diag_audio_dec.fetch_add(1, Ordering::Relaxed);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    }

    fn full_box(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut b = (((version as u32) << 24) | flags).to_be_bytes().to_vec();
        b.extend_from_slice(body);
        mp4_box(kind, &b)
    }

    /// An init segment plus one media segment of a 24000-timescale video
    /// track, laid out the way Shaka Packager writes B-frame content: tfdt 0,
    /// composition offsets that put the first presented frame at 2002, and
    /// (when `edit` is set) an edit list with `media_time` 2002 that brings
    /// it back to 0. Samples (dts, cts offset): (0, 2002), (1001, 5005),
    /// (2002, 2002).
    fn packaged_segment(edit: Option<u32>) -> Vec<u8> {
        let cat = |parts: &[Vec<u8>]| parts.concat();
        let zeros = |n: usize| vec![0u8; n];
        let u32s = |v: &[u32]| v.iter().flat_map(|x| x.to_be_bytes()).collect::<Vec<u8>>();
        let matrix = u32s(&[0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000]);

        let ftyp = mp4_box(b"ftyp", b"iso6\0\0\0\0iso6");
        let mvhd = full_box(
            b"mvhd",
            0,
            0,
            &cat(&[u32s(&[0, 0, 1000, 0, 0x10000]), vec![1, 0], zeros(10), matrix.clone(), zeros(24), u32s(&[2])]),
        );
        let tkhd = full_box(
            b"tkhd",
            0,
            3,
            &cat(&[u32s(&[0, 0, 1, 0, 0]), zeros(8), zeros(8), matrix, u32s(&[0, 0])]),
        );
        let edts = edit.map(|t| mp4_box(b"edts", &full_box(b"elst", 0, 0, &u32s(&[1, 0, t, 0x10000]))));
        let mdhd = full_box(b"mdhd", 0, 0, &cat(&[u32s(&[0, 0, 24000, 0]), vec![0x55, 0xc4, 0, 0]]));
        let hdlr = full_box(b"hdlr", 0, 0, &cat(&[u32s(&[0]), b"vide".to_vec(), zeros(12), vec![0]]));
        let stbl = mp4_box(
            b"stbl",
            &cat(&[
                full_box(b"stsd", 0, 0, &u32s(&[0])),
                full_box(b"stts", 0, 0, &u32s(&[0])),
                full_box(b"stsc", 0, 0, &u32s(&[0])),
                full_box(b"stsz", 0, 0, &u32s(&[0, 0])),
                full_box(b"stco", 0, 0, &u32s(&[0])),
            ]),
        );
        let dinf = mp4_box(b"dinf", &full_box(b"dref", 0, 0, &cat(&[u32s(&[1]), full_box(b"url ", 0, 1, &[])])));
        let minf = mp4_box(b"minf", &cat(&[full_box(b"vmhd", 0, 1, &zeros(8)), dinf, stbl]));
        let mdia = mp4_box(b"mdia", &cat(&[mdhd, hdlr, minf]));
        let trak = mp4_box(b"trak", &cat(&[tkhd, edts.unwrap_or_default(), mdia]));
        let mvex = mp4_box(b"mvex", &full_box(b"trex", 0, 0, &u32s(&[1, 1, 0, 0, 0])));
        let moov = mp4_box(b"moov", &cat(&[mvhd, trak, mvex]));

        let samples: [(u32, u32); 3] = [(1001, 2002), (1001, 5005), (1001, 2002)];
        let payload = [0xAAu8; 4];
        let trun_len = 8 + 4 + 4 + 4 + samples.len() * 12;
        let moof_len = 8 + 16 + 8 + (8 + 8) + (8 + 12) + trun_len;
        let mut runs = u32s(&[samples.len() as u32, (moof_len + 8) as u32]);
        for (dur, cts) in samples {
            runs.extend(u32s(&[dur, payload.len() as u32, cts]));
        }
        let traf = mp4_box(
            b"traf",
            &cat(&[
                full_box(b"tfhd", 0, 0x02_0000, &u32s(&[1])),
                full_box(b"tfdt", 1, 0, &0u64.to_be_bytes()),
                full_box(b"trun", 0, 0x000b01, &runs),
            ]),
        );
        let moof = mp4_box(b"moof", &cat(&[full_box(b"mfhd", 0, 0, &u32s(&[1])), traf]));
        assert_eq!(moof.len(), moof_len);
        let mdat = mp4_box(b"mdat", &payload.repeat(samples.len()));
        cat(&[ftyp, moov, moof, mdat])
    }

    fn presentation_times(data: &[u8]) -> Vec<i64> {
        mp4_sample_table(data).unwrap().into_iter().map(|(_, _, pts, _)| pts).collect()
    }

    #[test]
    fn the_edit_list_puts_the_first_presented_frame_at_zero() {
        assert_eq!(presentation_times(&packaged_segment(Some(2002))), vec![0, 4004, 2002]);
    }

    #[test]
    fn without_an_edit_list_the_composition_time_stands() {
        assert_eq!(presentation_times(&packaged_segment(None)), vec![2002, 6006, 4004]);
    }

    #[test]
    fn the_first_media_edit_counts_and_empty_edits_are_skipped() {
        assert_eq!(edit_list_offset(0, []), 0);
        assert_eq!(edit_list_offset(0, [1024]), 1024);
        assert_eq!(edit_list_offset(0, [u32::MAX as u64, 256]), 256);
        assert_eq!(edit_list_offset(1, [u64::MAX, 2002]), 2002);
        assert_eq!(edit_list_offset(0, [u32::MAX as u64]), 0);
    }

    #[test]
    fn composition_offset_wrapped_by_unsigned_read_is_negative() {
        assert_eq!(signed_composition_offset(0), 0);
        assert_eq!(signed_composition_offset(2), 2);
        assert_eq!(signed_composition_offset(u32::MAX as i64), -1);
        assert_eq!(signed_composition_offset((1i64 << 32) - 1001), -1001);
        // Already-correct negatives (a fixed re_mp4) pass through.
        assert_eq!(signed_composition_offset(-1), -1);
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    /// A codec with a single output buffer: while a finished frame sits in it,
    /// input is refused. The frame is finished only after a refusal, i.e. while
    /// the caller is already waiting, which is where a blocking submit hung.
    struct OneBufferDecoder {
        decoding: Option<i64>,
        finished: Option<i64>,
    }
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    impl HwVideoDecoder for OneBufferDecoder {
        fn configure(&mut self, _params: VideoDecoderParams) -> Result<(), crate::decoders::DecoderError> {
            Ok(())
        }
        fn submit(&mut self, _sample: &[u8], _pts_us: i64) -> Result<(), crate::decoders::DecoderError> {
            Err("submit would wait forever".into())
        }
        fn try_submit(&mut self, _sample: &[u8], pts_us: i64) -> Result<bool, crate::decoders::DecoderError> {
            if self.decoding.is_none() && self.finished.is_none() {
                self.decoding = Some(pts_us);
                return Ok(true);
            }
            if self.finished.is_none() {
                self.finished = self.decoding.take();
            }
            Ok(false)
        }
        fn try_recv(&mut self) -> Result<Option<DecodedVideoFrame>, crate::decoders::DecoderError> {
            Ok(self.finished.take().map(|pts_us| DecodedVideoFrame {
                pts_us,
                width: 16,
                height: 16,
                native: crate::decoders::PlatformFrame::FfmpegVideo(Arc::new(ffmpeg_next::frame::Video::empty())),
                desired_present_ns: 0,
                color: Default::default(),
                hdr_meta: None,
            }))
        }
        fn is_direct(&self) -> bool {
            true
        }
        fn signal_end_of_stream(&mut self) {
            self.finished = self.finished.take().or(self.decoding.take());
        }
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[tokio::test]
    async fn frames_finished_while_the_codec_refuses_input_are_collected() {
        let (seg_tx, seg_rx) = tokio::sync::mpsc::channel(4);
        let (frame_tx, mut frame_rx) = tokio::sync::mpsc::channel(16);
        let data = packaged_segment(None);
        seg_tx.send(DataSegment { id: 0, data: data.into() }).await.unwrap();
        drop(seg_tx);
        let task = video_decoder_task(
            seg_rx,
            frame_tx,
            Box::new(OneBufferDecoder { decoding: None, finished: None }),
            None,
            Vec::new(),
            Arc::new(Notify::new()),
            None,
            Arc::new(StatsState::default()),
            Arc::new(AtomicBool::new(false)),
            None,
            None,
            Arc::new(AtomicUsize::new(usize::MAX)),
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the decode loop hung on a full codec")
            .expect("decode");
        let mut pts = Vec::new();
        while let Some(f) = frame_rx.recv().await {
            pts.push(f.pts_us);
        }
        assert_eq!(pts.len(), 3, "every sample came out: {pts:?}");
    }

    struct NullDecoder;
    impl HwVideoDecoder for NullDecoder {
        fn configure(&mut self, _params: VideoDecoderParams) -> Result<(), crate::decoders::DecoderError> {
            Ok(())
        }
        fn submit(&mut self, _sample: &[u8], _pts_us: i64) -> Result<(), crate::decoders::DecoderError> {
            Ok(())
        }
        fn try_recv(&mut self) -> Result<Option<DecodedVideoFrame>, crate::decoders::DecoderError> {
            Ok(None)
        }
    }

    fn guard(handoff: &Arc<DecoderHandoff>) -> DecoderGuard {
        DecoderGuard {
            decoder: Some(Box::new(NullDecoder)),
            handoff: Some(Arc::clone(handoff)),
        }
    }

    #[test]
    fn decoder_is_parked_only_when_a_switch_asked_for_it() {
        let handoff = Arc::new(DecoderHandoff::new());
        drop(guard(&handoff));
        assert!(handoff.take().is_none(), "not requested: dropped");

        handoff.request();
        drop(guard(&handoff));
        assert!(handoff.take().is_some(), "requested: parked");
        assert!(handoff.take().is_none(), "take empties the slot");

        // take() also withdraws the request.
        drop(guard(&handoff));
        assert!(handoff.take().is_none());
    }

    #[test]
    fn cutoff_applies_only_while_requested_and_resets_on_take() {
        let handoff = DecoderHandoff::new();
        handoff.set_cutoff(42_042_000);
        assert!(!handoff.past_cutoff(50_000_000), "no request: no cutoff");
        handoff.request();
        assert!(!handoff.past_cutoff(36_119_000));
        assert!(handoff.past_cutoff(42_042_000));
        assert!(handoff.past_cutoff(42_125_000));
        let _ = handoff.take();
        handoff.request();
        assert!(!handoff.past_cutoff(42_125_000), "take resets the cutoff");
    }
}

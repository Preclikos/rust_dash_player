//! ABR video supervisor: owns the video pipeline inside one `play()` call and
//! performs make-before-break representation swaps.

use super::*;

// ---------------------------------------------------------------------------
// Video supervisor — owns the video pipeline lifecycle within one play()
// ---------------------------------------------------------------------------

/// Factory closure that produces a fresh `HwVideoDecoder`. The supervisor
/// invokes it once per spawned `video_play` (i.e. once per representation),
/// so the platform-specific decoder type stays out of this module.
pub(super) type VideoDecoderFactory = Arc<dyn Fn() -> Box<dyn HwVideoDecoder> + Send + Sync>;

/// Signal one half of a pipeline to stop: raise its flag and wake whatever is
/// parked on its notify.
///
/// The two always travel together — raising the flag alone leaves a task
/// asleep until its next timeout, and notifying alone lets it loop straight
/// back in. Nine call sites did both by hand.
fn signal_stop(flag: &AtomicBool, stop: &Notify) {
    flag.store(true, Ordering::Relaxed);
    stop.notify_waiters();
}

/// Direct mode: hold off configuring a codec while the host has no video
/// window (Home, another app on top: the host cleared it in
/// `surfaceDestroyed`). An ABR swap or retry that landed there configured
/// MediaCodec on the vanished Surface, failed with
/// `AMediaCodec_configure(direct): -10000` and cost a pipeline rebuild after
/// returning. Playback is held paused meanwhile (`SurfaceHold`), so waiting
/// loses nothing. Returns false when the pipeline is stopped while waiting.
async fn wait_for_video_window(window: &DirectWindow, direct: bool, stop_flag: &AtomicBool) -> bool {
    if !direct || window.is_set() {
        return true;
    }
    log::info!("[video] supervisor: no video surface, codec configure deferred until it is back");
    let t0 = Instant::now();
    while !window.is_set() {
        if stop_flag.load(Ordering::Relaxed) {
            return false;
        }
        crate::rt::sleep(Duration::from_millis(50)).await;
    }
    log::info!(
        "[video] supervisor: video surface back after {}ms, configuring the codec",
        t0.elapsed().as_millis()
    );
    true
}

// ---------------------------------------------------------------------------
// Tuning
// ---------------------------------------------------------------------------

/// Pipeline failures (network death mid-stream, decoder errors) are retried
/// from the current playback position with backoff, this many times in a
/// row. The count resets once playback has made [`PROGRESS_RESET_MS`] of
/// progress, so a long movie surviving three hiccups hours apart keeps
/// recovering, while a hard failure (dead URL, broken stream) exhausts
/// quickly and surfaces as `PlayerEvent::Error` instead of a fake
/// EndOfStream.
const MAX_PIPELINE_RETRIES: u32 = 3;
const PROGRESS_RESET_MS: u64 = 10_000;

/// Segments to buffer in NEW before tearing OLD down. One segment is seconds
/// of frames, which a HW decoder chews through far faster than real time, so
/// NEW's first frame reaches av_sync inside OLD's ~8-frame (~333 ms) drain.
const PRIME_TARGET: usize = 1;

/// Cap on how long to wait for that prefetch. Past this the swap goes ahead
/// and accepts a freeze for this one swap rather than stalling forever on a
/// dead or slow segment.
const PRIME_TIMEOUT: Duration = Duration::from_secs(8);

/// How long av_sync tolerates the teardown → first-NEW-frame hole before its
/// starvation detector may flip into Buffering. Configure + first GOP is
/// ~0.3–0.8 s (worst on MediaCodec direct); a swap that is really wedged
/// outlives the grace and buffers honestly.
const SWAP_GRACE: Duration = Duration::from_secs(3);

/// Measured CENC decrypt throughput on the slowest hardware we target (a
/// Google TV Streamer does ~16 MB/s: 11 MiB in ~680 ms). Used only to decide
/// how much lead a swap needs before a segment boundary, so erring low just
/// makes the swap pick a later boundary.
const DECRYPT_BYTES_PER_SEC: f64 = 16.0 * 1024.0 * 1024.0;

/// How long the swap may hold the OLD rung past the segment boundary waiting
/// for NEW's first segment to finish decrypting. OLD keeps decoding its
/// downloaded content meanwhile, so the hold costs the viewer nothing while
/// swapping unprepared costs a visible hole (~10 dropped frames on a 4K
/// upswitch). Sized to a whole segment (6 s ladders): a decrypt that has not
/// finished by then is wedged and the swap goes ahead regardless.
const PREPARE_READY_BUDGET: Duration = Duration::from_millis(5_000);

/// A switch at the end of the buffer: OLD plays its buffer down to this far
/// before the boundary while NEW only downloads; from there on it is the
/// ordinary switch to a boundary a few seconds ahead.
const SWITCH_LEAD_MS: u64 = 5_000;

/// Begin the swap this long before the boundary, so NEW's first GOP is
/// decoded by the time OLD's buffered tail drains.
const BOUNDARY_LEAD_MS: u64 = 150;

/// Never wait for the boundary forever (e.g. OLD stalls): cap and switch.
///
/// Not at the end of the buffer: OLD has nothing past the boundary there, so
/// a stalled or failed OLD ends the wait by itself (its decode runs out of
/// segments, or fails: both resolve its handle, and the tail wait is
/// bounded). The cap would only fire on a pause, and "switching mid-segment"
/// then puts NEW's first frame seconds ahead of the picture, frozen until
/// the playhead gets there.
const MAX_BOUNDARY_WAIT: Duration = Duration::from_secs(15);

/// At the end of the buffer OLD's decode ends by itself: it has fed its last
/// segment, while the frames it decoded (~0.3 s) are still on their way to
/// the screen. Tearing down there would drop its codec, and on the direct
/// path the frames with it, so the swap waits for the picture for as long as
/// it moves. The frames still in the codec may never come out without more
/// input, so a picture standing still this long ends the wait, as does a
/// pause. Short: the position watched runs on the audio clock and stands
/// still only once the sync loop has starved (300 ms), so this comes on top
/// of that. A kept decoder skips the wait altogether (see the loop).
const TAIL_STALL: Duration = Duration::from_millis(120);

/// How often the boundary wait looks at the picture once OLD has ended.
const TAIL_POLL: Duration = Duration::from_millis(30);

/// Download throughput the ABR estimator is currently seeing, in BYTES/s.
fn measured_download_bytes_per_sec(stats: &StatsState) -> f64 {
    stats.bandwidth_bps_estimate.load(Ordering::Relaxed) as f64 / 8.0
}

// ---------------------------------------------------------------------------
// Where a switch takes effect
// ---------------------------------------------------------------------------

/// What [`plan_switch_start`] looks at.
struct SwitchPlanInput<'a> {
    /// NEW's segments.
    segments: &'a [Segment],
    /// The picture's position on the absolute (segment) axis.
    pos: Duration,
    /// End of OLD's downloaded media, absolute ms; 0 = unknown.
    downloaded_to_ms: i64,
    /// OLD is downloading the segment that starts there.
    old_downloading: bool,
    at_buffer_end: bool,
    keep_ahead_ms: Option<u64>,
    /// NEW has the higher bitrate.
    moving_up: bool,
    new_bandwidth_bps: u64,
    download_bytes_per_sec: f64,
}

/// The next boundary was too close for NEW to be ready at it, so the switch
/// moved one segment later.
#[derive(Debug, PartialEq)]
struct LeadDeferral {
    lead: Duration,
    needed: Duration,
    segment_bytes: f64,
}

#[derive(Debug, PartialEq)]
enum SwitchStart {
    /// The rest of the title is downloaded already: nothing to switch.
    RestIsBuffered,
    /// NEW starts at this segment.
    At { index: usize, deferred: Option<LeadDeferral> },
}

/// Which of NEW's segments a soft switch starts at.
///
/// - Normally the next segment boundary after the picture: NEW starts on that
///   keyframe-aligned boundary and OLD plays up to it, so the two are
///   contiguous (NEW's first frame is not in the future) and the overlap for
///   the decoder to trim is tiny. Starting on the *current* segment would
///   make NEW decode seconds of throwaway frames to reach the splice.
/// - At the end of the buffer ([`SoftSwitch::at_buffer_end`]): the first
///   segment OLD has not downloaded. OLD may be halfway through that very
///   segment; it then downloads it too and that one segment is fetched twice
///   (the decode side cuts OLD at the boundary either way). With
///   [`SoftSwitch::keep_ahead_ms`] the splice comes earlier: the first
///   segment starting at or after that far ahead of the picture.
/// - The segment OLD is downloading at the end of its buffer is abandoned
///   by a down-switch (the download task stops at the soft end: on a link
///   that just collapsed it is the slow one) but finished by an up-switch,
///   which then starts after it: on a good link it is nearly in.
/// - Moving up, a boundary too close to have NEW downloaded and decrypted by
///   then (a 14 Mbps segment is ~1.5 MB of download plus ~0.7 s of CENC
///   decrypt on a TV SoC; arriving unprepared drops ~10 frames) moves the
///   switch one segment later: OLD keeps playing at its quality, which is
///   what make-before-break is for. Not moving down: a down-switch is
///   usually the buffer asking for help, and delaying it by a segment turns
///   a quality drop into a rebuffer.
fn plan_switch_start(input: &SwitchPlanInput) -> SwitchStart {
    let segs = input.segments;
    let mut start = find_segment_index(segs, input.pos);
    if start + 1 < segs.len() {
        start += 1;
    }
    if input.at_buffer_end {
        let mut frontier_ms = input.downloaded_to_ms;
        let mut kept_short = false;
        if let Some(keep) = input.keep_ahead_ms {
            let keep_at = input.pos + Duration::from_millis(keep);
            let idx = find_segment_index(segs, keep_at);
            let idx = match segs.get(idx) {
                Some(s) if s.start_time() < keep_at => idx + 1,
                _ => idx,
            };
            if let Some(s) = segs.get(idx) {
                let at = s.start_time().as_millis() as i64;
                kept_short = at < frontier_ms;
                frontier_ms = frontier_ms.min(at);
            }
        }
        let content_end_ms = segs.last().map_or(0, |s| s.end_time().as_millis() as i64);
        if frontier_ms > 0 && frontier_ms >= content_end_ms {
            return SwitchStart::RestIsBuffered;
        }
        if frontier_ms > 0 {
            start = start.max(find_segment_index(segs, Duration::from_millis(frontier_ms as u64)));
            if input.moving_up && input.old_downloading && !kept_short && start + 1 < segs.len() {
                start += 1;
            }
        }
    }
    let mut deferred = None;
    if input.moving_up {
        if let Some(seg) = segs.get(start) {
            let lead = seg.start_time().saturating_sub(input.pos);
            // Bytes from the manifest (bandwidth × segment duration), turned
            // into time by the two rates that bound us.
            let seg_secs = seg.end_time().saturating_sub(seg.start_time()).as_secs_f64();
            let bytes = input.new_bandwidth_bps as f64 / 8.0 * seg_secs;
            let dl_secs = bytes / input.download_bytes_per_sec.max(1.0);
            let prep_secs = bytes / DECRYPT_BYTES_PER_SEC;
            let needed = Duration::from_secs_f64((dl_secs + prep_secs) * 1.3);
            if lead < needed && start + 1 < segs.len() {
                deferred = Some(LeadDeferral { lead, needed, segment_bytes: bytes });
                start += 1;
            }
        }
    }
    SwitchStart::At { index: start, deferred }
}

/// A soft video switch handed to the supervisor.
#[derive(Clone)]
pub(crate) struct SoftSwitch {
    pub repr: VideoRepresentation,
    /// Splice where OLD's downloaded media ends instead of at the next
    /// segment boundary. The ABR engine's switches do: everything already
    /// downloaded plays, and NEW takes over behind it. Splicing at the next
    /// boundary threw the rest of the buffer away (up to 30 s and 96 MiB) and
    /// left one segment between the picture and a rebuffer, on every switch
    /// and in both directions — a down-switch, made because the link got
    /// worse, then had to rebuild the buffer through that worse link. In a
    /// network simulation of a Wi-Fi alternating 22/7 Mbps every 30 s this
    /// was most of the stalls and ~11 GB of discarded downloads in 20 × 15
    /// min (see `abr::tests::sim_*`). The test hook
    /// (`Player::change_video_track_soft`) keeps the next boundary, so a
    /// switch test sees its switch within seconds.
    pub at_buffer_end: bool,
    /// With `at_buffer_end`: NEW takes over this far ahead of the playhead
    /// when that comes before the end of the buffer, and OLD's media past it
    /// is dropped. An up-switch on a link with a wide margin sets it, so the
    /// better picture does not wait for a whole buffer of the lower rung
    /// (see `abr::upswitch_keep_ms`).
    pub keep_ahead_ms: Option<u64>,
}

/// A switch that could not start, for the ABR tick to take back:
/// (wanted, still playing).
pub(super) type FailedSwitch = Arc<StdMutex<Option<(VideoRepresentation, VideoRepresentation)>>>;

/// Long-lived task that owns the video pipeline for a single `play()` call.
/// It runs one representation's decode at a time and switches on ABR request.
///
/// Make-before-break soft-switch flow on receiving a new representation:
///   1. Compute the next segment in the NEW representation that starts after
///      the current playback PTS, so the first new frame can't land before the
///      last old frame on the timeline — or, for an ABR switch
///      ([`SoftSwitch::at_buffer_end`]), the first segment OLD has not
///      downloaded: OLD stops downloading there and plays its buffer out,
///      while NEW downloads behind it within the same buffer budget.
///   2. Prefetch NEW via [`video_prefetch`] — download its init + first
///      segment(s) into a buffer — WHILE the OLD pipeline keeps decoding and
///      feeding av_sync. Prefetch touches only the network, never the HW
///      decoder, so it can't collide with OLD's live decoder slot.
///   3. Once NEW has buffered `PRIME_TARGET` segments (or a timeout elapses),
///      tear OLD down: drop `soft_end`/stop_flag so its download + decode exit
///      and the single HW decoder slot frees.
///   4. Start NEW's decode ([`run_decode`]) from the prefetched buffer. Decode
///      is still sequential w.r.t. OLD — some HW decoder paths (Intel D3D11VA,
///      certain MediaCodec drivers) won't allocate a second instance while the
///      first is live — but because the segments are already local, NEW's first
///      frame is just a configure + first-GOP decode away, well inside OLD's
///      ~8-frame (~333 ms) buffer drain. So av_sync never starves and the swap
///      no longer shows the buffering freeze it did when the whole NEW startup
///      (download included) happened only after OLD stopped.
///
/// Audio keeps playing throughout — only the video pipeline is touched.
pub(super) async fn video_supervisor(
    // Pipeline generation id, for the logs (see video_sync_loop).
    gen: u64,
    initial_repr: VideoRepresentation,
    initial_start_index: usize,
    frame_sender: Sender<DecodedVideoFrame>,
    video_ready: Arc<Notify>,
    stop: Arc<Notify>,
    stop_flag: Arc<AtomicBool>,
    decryptor: Option<Arc<dyn Decryptor>>,
    decoder_factory: VideoDecoderFactory,
    http: Arc<HttpClient>,
    stats: Arc<StatsState>,
    mut switch_rx: tokio::sync::watch::Receiver<Option<SoftSwitch>>,
    position_ms: Arc<AtomicU64>,
    events: Arc<crate::debug::EventBus>,
    segments_in_flight: usize,
    // Content origin (first segment's absolute presentation time). position_ms
    // is 0-based, so we add this back to locate segments on a soft swap.
    origin: Duration,
    // Android direct mode video window (raw 0 = renderer path). Every
    // pipeline this supervisor spawns leases the CURRENT window at spawn
    // time: the host may have swapped it since the play() began (Home ->
    // back), and configuring an ABR swap or retry on the window captured at
    // play() hit the destroyed Surface (AMediaCodec_configure -10000,
    // "BufferQueue has been abandoned", then retries exhausted).
    video_window: Arc<DirectWindow>,
    hdr_decode_8bit: Arc<AtomicBool>,
    // Largest picture of the video ladder: decoders that can switch
    // resolution in place are configured for it (see `try_reconfigure`).
    ladder_max: (u32, u32),
    // Resume slot written when retries are exhausted: the NEXT play() call
    // starts from this position instead of zero ("continue where we
    // stopped" semantics for the consumer's manual retry).
    pending_resume: Arc<StdMutex<Option<Duration>>>,
    failed_switch: FailedSwitch,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Direct mode is decided by the window the play() started with.
    let direct = video_window.is_set();
    // ABR switches that keep the decoder park it here (see DecoderHandoff).
    let handoff = Arc::new(DecoderHandoff::new());
    let mut retry_attempt: u32 = 0;
    let mut last_fail_pos_ms: u64 = 0;
    // Every failure of the current streak, so the error that finally
    // reaches the host tells the whole story (the first failure is often the
    // cause, the last one only its echo through the retries).
    let mut failures = FailureLog::default();
    let spawn_pipeline = |repr: VideoRepresentation,
                          start_index: usize,
                          local_stop: Arc<Notify>,
                          local_stop_flag: Arc<AtomicBool>|
     -> (
        crate::rt::JoinHandle<Result<(), Box<dyn Error + Send + Sync>>>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
    ) {
        let soft_end = Arc::new(AtomicUsize::new(usize::MAX));
        let feed_end = Arc::new(AtomicUsize::new(usize::MAX));
        let handle = crate::rt::spawn(video_play(
            repr,
            start_index,
            video_ready.clone(),
            frame_sender.clone(),
            local_stop,
            local_stop_flag,
            decryptor.clone(),
            decoder_factory(),
            Arc::clone(&http),
            Arc::clone(&stats),
            segments_in_flight,
            soft_end.clone(),
            feed_end.clone(),
            video_window.lease(),
            Arc::clone(&hdr_decode_8bit),
            ladder_max,
            Some(Arc::clone(&handoff)),
        ));
        (handle, soft_end, feed_end)
    };

    // The pipeline currently feeding av_sync. `cur_*` are reassigned on each
    // swap. An ABR switch prefetches the NEW representation (network only — no
    // HW decoder) WHILE this one keeps decoding, then tears OLD down and brings
    // NEW's decode up from the prefetched buffer. That keeps av_sync fed across
    // the swap so it never hits its 300 ms starvation pause (the visible
    // "buffering" freeze): the gap shrinks from a full download + decode to a
    // local configure + first-GOP decode.
    let mut current_repr = initial_repr;
    let mut cur_stop = Arc::new(Notify::new());
    let mut cur_flag = Arc::new(AtomicBool::new(false));
    log::info!("[video gen {}] supervisor start (repr={} idx={})", gen, current_repr.id, initial_start_index);
    let (mut cur_handle, mut cur_soft_end, mut cur_feed_end) = spawn_pipeline(
        current_repr.clone(),
        initial_start_index,
        cur_stop.clone(),
        cur_flag.clone(),
    );
    // A warm-handoff pipeline's frames reach the main channel through its
    // gate pump, which can still be forwarding OLD's tail after OLD's decode
    // has ended. The next switch waits for it, or NEW's first frames
    // interleave with that tail.
    let mut cur_pump: Option<crate::rt::JoinHandle<()>> = None;

    loop {
        // Race: play-level stop, the current pipeline finishing on its own
        // (natural EOF — must propagate so the keepalive frame_sender drops,
        // the channel closes, and av_sync fires EndOfStream), or an ABR switch.
        let SoftSwitch { repr: new_repr, at_buffer_end, keep_ahead_ms } = loop {
            tokio::select! {
                _ = stop.notified() => {
                    stats.debug.log("end", format!("video supervisor: stop notified (flag {})", stop_flag.load(Ordering::Relaxed)));
                    signal_stop(&cur_flag, &cur_stop);
                    let _ = cur_handle.await;
                    return Ok(());
                }
                res = &mut cur_handle => {
                    let (detail, request_kind) = match res {
                        Ok(Ok(())) => {
                            // Natural EOF — propagate so the keepalive
                            // frame_sender drops, the channel closes, and
                            // av_sync fires EndOfStream.
                            log::info!("[video] supervisor: pipeline exited naturally; closing");
                            stats.debug.log("end", format!("video supervisor: pipeline {} exited naturally", current_repr.id));
                            return Ok(());
                        }
                        Ok(Err(e)) => (e.to_string(), crate::net::request_error_kind(e.as_ref())),
                        Err(e) => (format!("pipeline task panicked: {}", e), None),
                    };
                    if stop_flag.load(Ordering::Relaxed) {
                        // Teardown raced the failure — not an error.
                        return Ok(());
                    }
                    log::error!("[video] supervisor: pipeline failed: {}", detail);
                    stats.debug.log("pipeline", format!("video pipeline failed: {detail}"));

                    // Bounded retry-with-resume. Progress since the last
                    // failure resets the budget.
                    let pos_now = position_ms.load(Ordering::Relaxed);
                    if pos_now.saturating_sub(last_fail_pos_ms) > PROGRESS_RESET_MS {
                        retry_attempt = 0;
                        failures.clear();
                    }
                    last_fail_pos_ms = pos_now;
                    // A codec configured just as the host's Surface went away
                    // (Home during a swap) fails on the abandoned window. Not
                    // a broken stream: the retry below waits for the surface,
                    // so it does not spend the retry budget.
                    let surface_lost = direct && !video_window.is_set();
                    if surface_lost {
                        log::info!("[video] supervisor: failure while the video surface is gone, not counted as a retry");
                    } else {
                        retry_attempt += 1;
                    }
                    stats.pipeline_retries.fetch_add(1, Ordering::Relaxed);
                    failures.push(pos_now, surface_lost, &detail);
                    let licence_refused = detail.starts_with(net_io::LICENSE_ERROR_PREFIX);
                    if licence_refused || retry_attempt > MAX_PIPELINE_RETRIES {
                        if licence_refused {
                            log::error!("[video] supervisor: licence refused — giving up at {}ms (no retry)", pos_now);
                        } else {
                            log::error!(
                                "[video] supervisor: {} consecutive pipeline failures — giving up at {}ms",
                                retry_attempt - 1,
                                pos_now
                            );
                        }
                        // Park the position for the consumer's next play()
                        // ("continue where we stopped"), surface the error,
                        // and stop WITHOUT the fake EndOfStream (av_sync
                        // checks stop_flag before emitting EOS).
                        *pending_resume.lock().unwrap() =
                            Some(Duration::from_millis(pos_now));
                        let _ = events.send(PlayerEvent::Error {
                            kind: net_io::pipeline_error_kind(&detail, request_kind),
                            detail: failures.summarize(&detail, &stats),
                        });
                        signal_stop(&stop_flag, &stop);
                        return Err("video pipeline retries exhausted".into());
                    }
                    log::warn!(
                        "[video] supervisor: retrying pipeline ({}/{}) from {}ms",
                        retry_attempt,
                        MAX_PIPELINE_RETRIES,
                        pos_now
                    );
                    stats.debug.log(
                        "pipeline",
                        format!("retry {retry_attempt}/{MAX_PIPELINE_RETRIES} from {} s", pos_now / 1000),
                    );
                    // Backoff, abortable by stop. av_sync's starvation
                    // detection keeps the consumer in Buffering meanwhile.
                    tokio::select! {
                        _ = crate::rt::sleep(Duration::from_secs(retry_attempt as u64)) => {}
                        _ = stop.notified() => return Ok(()),
                    }
                    if stop_flag.load(Ordering::Relaxed) {
                        return Ok(());
                    }

                    // Respawn from the segment containing the current
                    // position; the splice trims re-decoded frames at/below
                    // the last rendered PTS so playback continues forward
                    // (no rewind). The retry task includes the prefetch, so
                    // a network failure during recovery lands back in this
                    // arm and consumes another attempt.
                    if !wait_for_video_window(&video_window, direct, &stop_flag).await {
                        return Ok(());
                    }
                    let pos_abs = Duration::from_millis(pos_now) + origin;
                    let resume_idx = find_segment_index(&current_repr.segments, pos_abs);
                    cur_stop = Arc::new(Notify::new());
                    cur_flag = Arc::new(AtomicBool::new(false));
                    cur_soft_end = Arc::new(AtomicUsize::new(usize::MAX));
                    cur_feed_end = Arc::new(AtomicUsize::new(usize::MAX));
                    cur_pump = None;
                    cur_handle = crate::rt::spawn({
                        let repr = current_repr.clone();
                        let stop = cur_stop.clone();
                        let flag = cur_flag.clone();
                        let soft_end = cur_soft_end.clone();
                        let feed_end = cur_feed_end.clone();
                        let decryptor = decryptor.clone();
                        let http = Arc::clone(&http);
                        let stats = Arc::clone(&stats);
                        let sender = frame_sender.clone();
                        let video_ready = video_ready.clone();
                        let decoder_factory = decoder_factory.clone();
                        let hdr_decode_8bit = Arc::clone(&hdr_decode_8bit);
                        let direct_window = video_window.lease();
                        let splice_pts_us = pos_abs.as_micros() as i64;
                        // A decoder parked by an interrupted switch still
                        // holds the HW slot: free it before building anew.
                        drop(handoff.take());
                        let handoff = Arc::clone(&handoff);
                        async move {
                            let pf = video_prefetch(
                                &repr,
                                resume_idx,
                                stop,
                                Arc::clone(&flag),
                                decryptor,
                                http,
                                Arc::clone(&stats),
                                segments_in_flight,
                                soft_end,
                                feed_end,
                                usize::MAX,
                                None,
                            )
                            .await?;
                            run_decode(
                                pf,
                                sender,
                                video_ready,
                                DecoderSource::New(decoder_factory()),
                                stats,
                                flag,
                                Some(SwapSplice {
                                    started: Instant::now(),
                                    skip_below_pts_us: splice_pts_us,
                                }),
                                direct_window,
                                hdr_decode_8bit,
                                ladder_max,
                                Some(handoff),
                            )
                            .await
                        }
                    });
                    continue;
                }
                _ = async {
                    if stop_flag.load(Ordering::Relaxed) {
                        return;
                    }
                    let _ = switch_rx.changed().await;
                } => {
                    if stop_flag.load(Ordering::Relaxed) {
                        stats.debug.log("end", "video supervisor: stop flag on a switch request");
                        signal_stop(&cur_flag, &cur_stop);
                        let _ = cur_handle.await;
                        return Ok(());
                    }
                    if let Some(new) = switch_rx.borrow_and_update().clone() {
                        break new;
                    }
                    // Spurious None — keep waiting.
                }
            }
        };

        // Avoid swapping to the same representation (the ABR engine guards
        // this too, but explicit is cheap and idempotent).
        if new_repr.id == current_repr.id {
            continue;
        }

        // Where NEW starts (see `plan_switch_start`). position_ms is 0-based,
        // segment times absolute: add the origin.
        let pos = Duration::from_millis(position_ms.load(Ordering::Relaxed)) + origin;
        let plan = plan_switch_start(&SwitchPlanInput {
            segments: &new_repr.segments,
            pos,
            downloaded_to_ms: stats.last_decoded_pts_ms.load(Ordering::Relaxed),
            old_downloading: stats.video_download_in_flight.lock().unwrap().is_some(),
            at_buffer_end,
            keep_ahead_ms,
            moving_up: new_repr.bandwidth > current_repr.bandwidth,
            new_bandwidth_bps: new_repr.bandwidth,
            download_bytes_per_sec: measured_download_bytes_per_sec(&stats),
        });
        let new_start = match plan {
            SwitchStart::RestIsBuffered => {
                // `abr_tick` does not ask for this; a request racing the
                // last download can.
                log::info!("[abr] switch to repr {} skipped: the rest of the title is buffered", new_repr.id);
                continue;
            }
            SwitchStart::At { index, deferred } => {
                if let Some(d) = deferred {
                    log::info!(
                        "[abr] next boundary is only {}ms away, need ~{}ms to have seg {} ready ({:.1} MiB) — switching one segment later",
                        d.lead.as_millis(),
                        d.needed.as_millis(),
                        index - 1,
                        d.segment_bytes / (1024.0 * 1024.0)
                    );
                }
                index
            }
        };

        let boundary_ahead_ms = new_repr
            .segments
            .get(new_start)
            .map(|s| s.start_time().saturating_sub(pos).as_millis() as u64)
            .unwrap_or(0);
        log::info!(
            "[abr] soft switch: repr {} -> {} from seg {} (pos {}ms, {}ms ahead{})",
            current_repr.id,
            new_repr.id,
            new_start,
            pos.as_millis(),
            boundary_ahead_ms,
            if at_buffer_end { ", at the end of the buffer" } else { "" }
        );
        stats.debug.log(
            "abr",
            format!(
                "switch repr {} ({}p) -> {} ({}p) from segment {} ({:.1} s ahead), measured {:.1} Mb/s",
                current_repr.id,
                current_repr.height,
                new_repr.id,
                new_repr.height,
                new_start,
                boundary_ahead_ms as f64 / 1000.0,
                measured_download_bytes_per_sec(&stats) * 8.0 / 1_000_000.0
            ),
        );
        let swap_t0 = Instant::now();
        // Keep OLD's decoder when its decode task ends (it may end at the
        // soft-capped boundary before step 3): NEW reconfigures it in place
        // where the decoder can, instead of a teardown and a new instance.
        // The warm-handoff platforms cancel this below.
        handoff.request();

        // --- Make-before-break, step 1: prefetch NEW while OLD keeps playing.
        // `video_prefetch` only downloads — it never allocates the HW decoder,
        // so it can't collide with OLD's live decoder slot.
        let new_stop = Arc::new(Notify::new());
        let new_flag = Arc::new(AtomicBool::new(false));
        let new_soft_end = Arc::new(AtomicUsize::new(usize::MAX));
        let new_feed_end = Arc::new(AtomicUsize::new(usize::MAX));
        // OLD's segments still ahead of the picture, counted against NEW's
        // download budget while OLD plays its buffer out (see download_task).
        let old_ahead_segments = |segs: &[Segment]| {
            let pos = Duration::from_millis(position_ms.load(Ordering::Relaxed)) + origin;
            new_start.saturating_sub(find_segment_index(segs, pos))
        };
        let held = at_buffer_end.then(|| Arc::new(AtomicUsize::new(old_ahead_segments(&new_repr.segments))));
        let mut new_pf = tokio::select! {
            r = video_prefetch(
                &new_repr,
                new_start,
                new_stop.clone(),
                new_flag.clone(),
                decryptor.clone(),
                Arc::clone(&http),
                Arc::clone(&stats),
                segments_in_flight,
                new_soft_end.clone(),
                new_feed_end.clone(),
                PRIME_TARGET,
                held.clone(),
            ) => match r {
                Ok(pf) => pf,
                Err(e) => {
                    // NEW couldn't even begin downloading — keep OLD playing.
                    log::error!(
                        "[abr] prefetch of repr {} failed; staying on {}: {}",
                        new_repr.id, current_repr.id, e
                    );
                    *failed_switch.lock().unwrap() = Some((new_repr, current_repr.clone()));
                    continue;
                }
            },
            _ = stop.notified() => {
                stats.debug.log("end", format!("video supervisor: stop notified during an ABR switch (flag {})", stop_flag.load(Ordering::Relaxed)));
                signal_stop(&cur_flag, &cur_stop);
                let _ = cur_handle.await;
                return Ok(());
            }
            res = &mut cur_handle => {
                // OLD ended before NEW even started; nothing to swap into.
                let (detail, request_kind) = match res {
                    // Natural EOF during the prefetch: close as usual.
                    Ok(Ok(())) => {
                        stats.debug.log(
                            "end",
                            format!("video supervisor: pipeline {} exited during the ABR prefetch", current_repr.id),
                        );
                        return Ok(());
                    }
                    Ok(Err(e)) => (e.to_string(), crate::net::request_error_kind(e.as_ref())),
                    Err(e) => (format!("pipeline task panicked: {}", e), None),
                };
                signal_stop(&new_flag, &new_stop);
                if stop_flag.load(Ordering::Relaxed) {
                    return Ok(());
                }
                // Returning Ok here would close the channel and av_sync
                // would report EndOfStream: the film "ends" mid-way with no
                // error. Surface it like exhausted retries instead: park the
                // position and report the error, so the host can resume
                // where playback stopped.
                let pos_now = position_ms.load(Ordering::Relaxed);
                log::error!(
                    "[video] supervisor: pipeline failed during an ABR prefetch at {}ms: {}",
                    pos_now, detail
                );
                stats.debug.log("pipeline", format!("failed during an ABR prefetch: {detail}"));
                *pending_resume.lock().unwrap() = Some(Duration::from_millis(pos_now));
                failures.push(pos_now, false, &detail);
                let _ = events.send(PlayerEvent::Error {
                    kind: net_io::pipeline_error_kind(&detail, request_kind),
                    detail: failures.summarize(&format!("during an ABR switch: {detail}"), &stats),
                });
                signal_stop(&stop_flag, &stop);
                return Err("video pipeline failed during an ABR prefetch".into());
            }
        };

        // At the end of OLD's buffer: OLD downloads nothing past it from here
        // on, and NEW's downloads continue the buffer gauge right where
        // OLD's stop. Left to OLD, the gauge would read only OLD's shrinking
        // tail for the whole wait, and the ABR engine would see a buffer
        // running dry that is in fact being refilled by NEW.
        if at_buffer_end {
            cur_soft_end.store(new_start, Ordering::Relaxed);
            new_pf.take_over_buffer_gauge(&stats);
        }

        // --- step 2: wait until NEW has buffered enough to decode without a
        // network wait. OLD keeps feeding av_sync throughout.
        let primed = Arc::clone(&new_pf.primed);
        let mut old_done = false;
        // Why OLD ended early, if it failed (see the check after step 2.5).
        let mut old_error: Option<String> = None;
        tokio::select! {
            _ = primed.notified() => {
                log::info!("[abr] NEW primed {}ms after switch", swap_t0.elapsed().as_millis());
                // Get the decrypt of NEW's first segment off the critical path
                // while OLD still has seconds to play (see start_first_prepare).
                new_pf.start_first_prepare();
            }
            _ = crate::rt::sleep(PRIME_TIMEOUT) => {
                log::warn!(
                    "[abr] prefetch prime timed out after {}ms; swapping anyway",
                    swap_t0.elapsed().as_millis()
                );
            }
            _ = stop.notified() => {
                stats.debug.log("end", format!("video supervisor: stop notified during an ABR switch (flag {})", stop_flag.load(Ordering::Relaxed)));
                // Tear NEW's prefetch down (the flag makes download_task exit;
                // dropping new_pf closes its channel too) and OLD, then exit.
                signal_stop(&new_flag, &new_stop);
                signal_stop(&cur_flag, &cur_stop);
                let _ = cur_handle.await;
                return Ok(());
            }
            res = &mut cur_handle => {
                // OLD reached EOF while NEW was priming — bring NEW up anyway.
                if let Ok(Err(e)) = res {
                    log::error!("[video] supervisor: pipeline failed during prime: {}", e);
                    old_error = Some(e.to_string());
                }
                old_done = true;
            }
        }

        // --- step 2.5: let OLD play up to the chosen boundary so NEW (which
        // starts there) isn't in the future. OLD keeps rendering at its current
        // quality the whole time — no freeze; the switch just lands on a
        // segment boundary, like every production DASH player. Cap OLD's
        // download at the boundary so it can't run on while we wait.
        cur_soft_end.store(new_start, Ordering::Relaxed);
        let boundary_ms = new_repr
            .segments
            .get(new_start)
            .map(|s| s.start_time().as_millis() as u64)
            .unwrap_or(0);
        if boundary_ms != 0 {
            handoff.set_cutoff(boundary_ms as i64 * 1000);
        }

        // --- step 2.55, at the end of the buffer only: OLD plays its buffer
        // down to the last few seconds before the boundary while NEW only
        // downloads (within the shared budget, `held`). From there on the
        // switch is the ordinary one: a boundary a few seconds ahead. Starting
        // the warm decode below now would keep a second decoder alive beside
        // OLD for the whole buffer, 30 s and more.
        if at_buffer_end && boundary_ms != 0 {
            loop {
                if let Some(held) = &held {
                    held.store(old_ahead_segments(&new_repr.segments), Ordering::Relaxed);
                }
                let rendered_abs = position_ms.load(Ordering::Relaxed) + origin.as_millis() as u64;
                if old_done || rendered_abs + SWITCH_LEAD_MS >= boundary_ms {
                    break;
                }
                let remaining = boundary_ms - (rendered_abs + SWITCH_LEAD_MS);
                tokio::select! {
                    _ = crate::rt::sleep(Duration::from_millis(remaining.min(250))) => {}
                    _ = stop.notified() => {
                        stats.debug.log("end", format!("video supervisor: stop notified during an ABR switch (flag {})", stop_flag.load(Ordering::Relaxed)));
                        signal_stop(&new_flag, &new_stop);
                        signal_stop(&cur_flag, &cur_stop);
                        let _ = cur_handle.await;
                        return Ok(());
                    }
                    res = &mut cur_handle => {
                        if let Ok(Err(e)) = res {
                            log::error!("[video] supervisor: pipeline failed while playing out its buffer: {}", e);
                            old_error = Some(e.to_string());
                        }
                        old_done = true;
                    }
                }
            }
            log::info!(
                "[abr] OLD's buffer played down to the switch lead {}ms after the switch request",
                swap_t0.elapsed().as_millis()
            );
        }

        // --- step 2.6, renderer-path platforms only: warm handoff. Desktop
        // hw decoders (D3D11VA/VAAPI/VideoToolbox) can coexist, unlike
        // Android's single direct-mode MediaCodec slot — so configure NEW and
        // decode its first GOP NOW, while OLD is still rendering toward the
        // boundary, parking the decoded frames behind a gate. After OLD's
        // teardown the gate opens and NEW's frames follow OLD's tail with no
        // decoder spin-up in between. This *removes* the teardown→first-frame
        // hole (~0.5 s of frozen picture on every ABR switch) instead of
        // merely masking it (see swap_grace_deadline, which still covers the
        // direct-mode path and any warm-up that outlives the boundary wait).
        let mut new_pf = Some(new_pf);
        // Only where two concurrent HW decoder instances are verified safe:
        // FFmpeg D3D11VA/VAAPI (Windows/Linux). Android is out — even the GL
        // path decodes via MediaCodec and a second concurrent 4K instance is
        // not guaranteed on TV/mobile SoCs. Apple (VideoToolbox) is out after
        // a field report: the ios-v0.1.7 build with warm handoff enabled
        // flickered — two VT sessions + parked CVPixelBuffers need their own
        // validation before this can be re-enabled there. Everywhere else the
        // swap grace window still hides the switch.
        // Android direct mode is excluded for a reason that is NOT the SoC
        // instance limit (kirkwood advertises four): both decoders would have
        // to produce into the SAME output Surface, and a BufferQueue accepts
        // one producer. The instance count only becomes the question on the
        // Android GL path, where each decoder owns its own ImageReader — and
        // that needs a device on that path to verify before it is turned on,
        // so it stays off rather than assumed.
        //
        // The browser (WebCodecs) joins them: VideoDecoder instances are
        // independent objects with nothing shared, and two side by side is the
        // ordinary MSE-player case in Chrome/Edge/Safari; the 2-frame gate
        // keeps NEW from pinning more than two VideoFrames while it waits.
        let warm_capable = cfg!(any(target_os = "windows", target_os = "linux", target_arch = "wasm32"))
            && video_window.lease().raw() == 0;
        let warm = if warm_capable && boundary_ms != 0 {
            // Tiny gate on purpose: each held frame pins a surface from the
            // decoder's fixed hw frame pool (D3D11VA/VAAPI), and holding a
            // dozen while nothing drains exhausts the pool — send_packet then
            // fails with ENOMEM and the whole pipeline falls into retry. Two
            // held frames prove the decoder is configured and producing
            // (that's all the warm-up needs); the decode task simply blocks on
            // the gate until release, keeping the pool healthy.
            let (gate_tx, mut gate_rx) =
                tokio::sync::mpsc::channel::<DecodedVideoFrame>(2);
            let release = Arc::new(Notify::new());
            // Buffer-then-forward pump: holds whatever NEW decodes until the
            // supervisor opens the gate (post-teardown), then becomes a plain
            // forwarder into the main frame channel. If NEW's decode dies
            // before release (stop/error), the gate closes and the pump just
            // flushes and exits — the supervisor's retry handles the rest.
            let pump = crate::rt::spawn({
                let sender = frame_sender.clone();
                let release = Arc::clone(&release);
                async move {
                    // Do NOT read the gate before release: draining it here
                    // would defeat its backpressure and let NEW decode ahead
                    // unboundedly — every decoded frame pins a surface in the
                    // decoder's FIXED hw frame pool, which exhausts after ~19
                    // frames and kills the pipeline with send_packet ENOMEM.
                    // Parked like this, NEW blocks on the full gate with just
                    // gate+reorder frames outstanding: configured, first GOP
                    // decoded, pool healthy.
                    release.notified().await;
                    while let Some(f) = gate_rx.recv().await {
                        if sender.send(f).await.is_err() {
                            return;
                        }
                    }
                }
            });
            // Splice exactly at the boundary: OLD's download is soft-capped to
            // this segment index, so everything below the boundary is OLD's
            // and NEW keeps the boundary frame up (the trim is `<=`, hence -1).
            let splice_pts_us = boundary_ms as i64 * 1000 - 1;
            // ...and OLD feeds nothing from that segment on. It may have
            // downloaded it already (the buffer runs well ahead); decoding it
            // put up to a few hundred ms of OLD past the boundary on screen,
            // and NEW's boundary frame then stepped the picture back.
            cur_feed_end.store(new_start, Ordering::Relaxed);
            // Two decoders run side by side here: OLD keeps its own.
            drop(handoff.take());
            let handle = crate::rt::spawn(run_decode(
                new_pf.take().unwrap(),
                gate_tx,
                video_ready.clone(),
                DecoderSource::New(decoder_factory()),
                Arc::clone(&stats),
                new_flag.clone(),
                Some(SwapSplice {
                    started: Instant::now(),
                    skip_below_pts_us: splice_pts_us,
                }),
                video_window.lease(),
                Arc::clone(&hdr_decode_8bit),
                ladder_max,
                Some(Arc::clone(&handoff)),
            ));
            Some((handle, release, pump))
        } else {
            None
        };
        let wait_start = Instant::now();
        let mut tail_pos = u64::MAX;
        let mut tail_moved = Instant::now();
        while boundary_ms != 0 && (!old_done || (at_buffer_end && old_error.is_none())) {
            if let Some(held) = &held {
                held.store(old_ahead_segments(&new_repr.segments), Ordering::Relaxed);
            }
            let rendered_abs =
                position_ms.load(Ordering::Relaxed) + origin.as_millis() as u64;
            if rendered_abs + BOUNDARY_LEAD_MS >= boundary_ms {
                break;
            }
            if old_done && handoff.is_parked() {
                // OLD's decoder is kept for NEW: what it delivered stays
                // valid and nothing more will come out of it (its last
                // frames before the boundary wait inside the codec for
                // input that never comes). Waiting for the picture would
                // only let the sync loop starve into buffering.
                log::info!(
                    "[abr] OLD ended {}ms before the boundary with its decoder kept; switching",
                    boundary_ms.saturating_sub(rendered_abs)
                );
                break;
            }
            if old_done {
                if rendered_abs != tail_pos {
                    tail_pos = rendered_abs;
                    tail_moved = Instant::now();
                } else if tail_moved.elapsed() >= TAIL_STALL {
                    log::info!(
                        "[abr] OLD's tail ended {}ms before the boundary; switching",
                        boundary_ms - rendered_abs
                    );
                    break;
                }
            }
            if !at_buffer_end && wait_start.elapsed() >= MAX_BOUNDARY_WAIT {
                log::warn!("[abr] boundary wait hit cap; switching mid-segment");
                break;
            }
            let remaining = boundary_ms - (rendered_abs + BOUNDARY_LEAD_MS);
            tokio::select! {
                _ = crate::rt::sleep(if old_done { TAIL_POLL } else { Duration::from_millis(remaining.min(120)) }) => {}
                _ = stop.notified() => {
                    stats.debug.log("end", format!("video supervisor: stop notified during an ABR switch (flag {})", stop_flag.load(Ordering::Relaxed)));
                    signal_stop(&new_flag, &new_stop);
                    // Unblock a warm NEW decode parked on its full gate so it
                    // can observe the flag and drop the HW decoder — otherwise
                    // it (and the decoder slot) would leak past this stop.
                    if let Some((_, release, _)) = warm.as_ref() {
                        release.notify_one();
                    }
                    signal_stop(&cur_flag, &cur_stop);
                    if !old_done {
                        let _ = cur_handle.await;
                    }
                    return Ok(());
                }
                res = &mut cur_handle, if !old_done => {
                    if let Ok(Err(e)) = res {
                        log::error!("[video] supervisor: pipeline failed during boundary wait: {}", e);
                        old_error = Some(e.to_string());
                    }
                    old_done = true;
                }
            }
        }
        log::info!(
            "[abr] reached boundary {}ms after switch (pos≈{}ms boundary={}ms)",
            swap_t0.elapsed().as_millis(),
            position_ms.load(Ordering::Relaxed) + origin.as_millis() as u64,
            boundary_ms
        );

        // OLD FAILED before the picture reached the boundary (e.g. Home during
        // the swap: its codec configure hit the vanished Surface). NEW starts
        // AT the boundary, so carrying on would leave nothing to show between
        // here and there: the picture waits for a frame in the future while
        // audio waits for the picture, black and frozen until the next switch.
        // Keep the switch but rebuild it from the current position, through
        // the retry path (which also waits for the surface to come back).
        if let Some(e) = old_error.take() {
            let rendered_abs = position_ms.load(Ordering::Relaxed) + origin.as_millis() as u64;
            if boundary_ms != 0 && rendered_abs + BOUNDARY_LEAD_MS < boundary_ms {
                log::warn!(
                    "[abr] OLD failed at {}ms, before the boundary at {}ms: rebuilding repr {} from the current position",
                    rendered_abs, boundary_ms, new_repr.id
                );
                signal_stop(&new_flag, &new_stop);
                if let Some((_, release, _)) = warm.as_ref() {
                    release.notify_one();
                }
                drop(handoff.take());
                let _ = events.send(PlayerEvent::TrackChanged {
                    kind: TrackKind::Video,
                    info: video_track_info(&new_repr),
                });
                current_repr = new_repr;
                cur_handle = crate::rt::spawn(async move { Err(e.into()) });
                continue;
            }
        }

        // Reaching the boundary is not the same as being READY at it. The
        // decrypt of NEW's first segment was started back when the prefetch
        // primed, but it costs ~0.65 s for a 14 Mbps segment and the switch
        // request lands at an arbitrary phase — ask for one 1.1 s before the
        // boundary and it is still running when we get here. Tearing OLD down
        // on top of that is what turned an upswitch into ~10 dropped frames.
        //
        // So wait for it. OLD is still decoding and still has downloaded
        // content past the boundary (its soft cap is only applied below), so
        // this costs the viewer nothing — the splice simply lands a few
        // hundred ms later inside NEW's first segment, which is 6 s long.
        // Bounded, because a wedged prepare must not hold the swap forever.
        if let Some(pf) = new_pf.as_mut() {
            if let Some(h) = pf.first_prepared.as_ref() {
                let wait_t0 = Instant::now();
                // Hold while OLD is still alive to cover the wait; once OLD
                // has run out there is nothing left to show and the swap must
                // proceed whatever state NEW is in.
                while !h.is_finished()
                    && wait_t0.elapsed() < PREPARE_READY_BUDGET
                    && !old_done
                    && !cur_handle.is_finished()
                {
                    crate::rt::sleep(Duration::from_millis(10)).await;
                }
                let waited = wait_t0.elapsed();
                // Only worth the operator's attention when the budget ran
                // out - that means the swap went ahead unprepared and the
                // viewer may have seen it. A short, successful hold is detail.
                if !h.is_finished() {
                    log::warn!(
                        "[abr] NEW's decrypt did not finish within {}ms at the boundary;                          swapping anyway",
                        waited.as_millis()
                    );
                } else if waited > Duration::from_millis(20) {
                    log::debug!(
                        "[abr] held OLD {}ms at the boundary for NEW's decrypt",
                        waited.as_millis()
                    );
                }
            }
        }

        let _ = events.send(PlayerEvent::TrackChanged {
            kind: TrackKind::Video,
            info: video_track_info(&new_repr),
        });

        // --- step 3: tear OLD down (frees the single HW decoder slot), then
        // start NEW's decode from the already-downloaded buffer. soft_end is
        // belt-and-braces alongside the flag + notify. `cur_handle` is only
        // awaited if it didn't already finish above (a JoinHandle must not be
        // polled twice).
        // From here until NEW's first frame reaches av_sync there is a planned
        // frame hole; arm the grace window so the starvation detector doesn't
        // flash Buffering + pause audio over it (the "spinner blink on every
        // ABR switch").
        *stats.swap_grace_deadline.lock().unwrap() = Some(Instant::now() + SWAP_GRACE);
        if !old_done {
            cur_soft_end.store(new_start, Ordering::Relaxed);
            signal_stop(&cur_flag, &cur_stop);
            log::info!("[video gen {}] soft-swap: awaiting OLD repr {} decode teardown", gen, current_repr.id);
            let _ = cur_handle.await;
            log::info!("[video gen {}] soft-swap: OLD repr {} decode joined", gen, current_repr.id);
        } else {
            log::info!("[video gen {}] soft-swap: OLD repr {} already done", gen, current_repr.id);
        }
        // OLD is gone: NEW's download is now the only thing feeding the
        // picture, so it becomes the pipeline that publishes buffer-ahead.
        if let Some(pf) = new_pf.as_ref() {
            pf.take_over_buffer_gauge(&stats);
        }
        // ...and its download budget is the whole buffer again.
        if let Some(held) = &held {
            held.store(0, Ordering::Relaxed);
        }

        // OLD's decode has ended; when it came in through a warm handoff, its
        // pump may still hold a frame or two of its tail. Let that reach the
        // main channel first. Bounded: the channel may be full while paused.
        if let Some(mut pump) = cur_pump.take() {
            tokio::select! {
                _ = &mut pump => {}
                _ = crate::rt::sleep(Duration::from_secs(1)) => {
                    log::warn!("[abr] OLD's frame pump still busy after 1 s; starting NEW anyway");
                }
            }
        }

        cur_handle = match warm {
            // Warm handoff: NEW is already configured with its first GOP
            // decoded and parked — just open the gate. Its frames land in the
            // main channel right behind OLD's tail.
            Some((handle, release, pump)) => {
                cur_pump = Some(pump);
                release.notify_one();
                log::info!(
                    "[abr] OLD torn down {}ms after switch; warm handoff gate opened",
                    swap_t0.elapsed().as_millis()
                );
                handle
            }
            // Direct-mode path (single MediaCodec slot): NEW's decoder may
            // only exist now that OLD's is dropped.
            //
            // Splice NEW onto OLD's tail at the last RENDERED pts so NEW
            // resumes on the very next frame — forward-contiguous, no rewind
            // and no future-PTS frame to wait on.
            //
            // This used to read `stats.last_decoded_pts_ms`, but that is the
            // DOWNLOAD high-water (set in video_prefetch's segment-done
            // callback), not the last frame OLD actually showed. On a
            // low-bitrate OLD the downloader races many seconds ahead of the
            // picture, so trimming NEW to it discarded every frame between the
            // boundary and the download head — the renderer then had no frame
            // at the current position and stalled ("[vsync] no frame →
            // buffering") for seconds on every swap while audio (own clock)
            // and the downloader kept running (the "everything plays but no
            // frames reach the screen" freeze, on every platform). The render
            // position (position_ms + origin, same expression the boundary
            // wait above uses) is where OLD's picture actually is, so NEW
            // splices there cleanly.
            None => {
                if !wait_for_video_window(&video_window, direct, &stop_flag).await {
                    stats.debug.log("end", "video supervisor: stopped while waiting for the surface (switch)");
                    signal_stop(&new_flag, &new_stop);
                    return Ok(());
                }
                let rendered_abs_ms =
                    position_ms.load(Ordering::Relaxed) + origin.as_millis() as u64;
                let splice_pts_us = rendered_abs_ms as i64 * 1000;
                log::info!(
                    "[abr] OLD torn down {}ms after switch; NEW trimmed to pts>{}ms",
                    swap_t0.elapsed().as_millis(),
                    splice_pts_us / 1000
                );
                let decode_t0 = Instant::now();
                let pf = new_pf.take().expect("new_pf unconsumed on non-warm path");
                let window = video_window.lease();
                let params = video_decoder_params(&pf, &window, &hdr_decode_8bit, ladder_max);
                // OLD's decoder, parked when its decode task ended. Reuse it
                // where it can switch in place; otherwise drop it FIRST (it
                // holds the HW slot), then build NEW's.
                let source = match handoff.take() {
                    Some(mut kept) => {
                        if kept.try_reconfigure(&params) {
                            log::info!(
                                "[abr] decoder kept: reconfigured in place for repr {} ({}x{})",
                                new_repr.id, pf.width, pf.height
                            );
                            stats.debug.log(
                                "abr",
                                format!("decoder kept across the switch ({}x{})", pf.width, pf.height),
                            );
                            DecoderSource::Reconfigured(kept)
                        } else {
                            drop(kept);
                            DecoderSource::New(decoder_factory())
                        }
                    }
                    None => DecoderSource::New(decoder_factory()),
                };
                crate::rt::spawn(run_decode(
                    pf,
                    frame_sender.clone(),
                    video_ready.clone(),
                    source,
                    Arc::clone(&stats),
                    new_flag.clone(),
                    Some(SwapSplice {
                        started: decode_t0,
                        skip_below_pts_us: splice_pts_us,
                    }),
                    window,
                    Arc::clone(&hdr_decode_8bit),
                    ladder_max,
                    Some(Arc::clone(&handoff)),
                ))
            }
        };
        cur_stop = new_stop;
        cur_flag = new_flag;
        cur_soft_end = new_soft_end;
        cur_feed_end = new_feed_end;
        current_repr = new_repr;
    }
}


/// The failures of one retry streak, for the error the host finally gets.
///
/// Not just the last failure: with retries that is usually the least
/// telling one. The first failure (a codec that would not
/// configure because another one still held the hardware, a decode error at
/// a given frame) is the cause, and the next ones are the rebuilt pipeline
/// tripping over the same thing.
#[derive(Default)]
struct FailureLog {
    entries: Vec<(u64, bool, String)>,
}

impl FailureLog {
    /// Earlier failures are cut to this; the final one is kept whole.
    const EARLIER_MAX_CHARS: usize = 240;
    const MAX_ENTRIES: usize = 8;

    fn push(&mut self, pos_ms: u64, surface_lost: bool, detail: &str) {
        if self.entries.len() >= Self::MAX_ENTRIES {
            self.entries.remove(1); // keep the first: it is the likely cause
        }
        self.entries.push((pos_ms, surface_lost, detail.to_string()));
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    /// `last` first (it is what the error kind was derived from), then the
    /// streak and the engine's counters at the moment it gave up.
    fn summarize(&self, last: &str, stats: &StatsState) -> String {
        let mut out = String::from(last);
        let earlier = &self.entries[..self.entries.len().saturating_sub(1)];
        out.push_str(&format!(
            " | gave up after {} failure(s); decoded {} dropped {} frames; decoder {:?}",
            self.entries.len().max(1),
            stats.video_frames_decoded.load(Ordering::Relaxed),
            stats.video_frames_dropped.load(Ordering::Relaxed),
            stats.decoder_name.lock().map(|n| n.clone()).unwrap_or_default(),
        ));
        for (i, (pos_ms, surface_lost, detail)) in earlier.iter().enumerate() {
            let short: String = detail.chars().take(Self::EARLIER_MAX_CHARS).collect();
            let cut = if short.len() < detail.len() { "…" } else { "" };
            let lost = if *surface_lost { " (surface gone)" } else { "" };
            out.push_str(&format!(" | #{} at {}s{}: {}{}", i + 1, pos_ms / 1000, lost, short, cut));
        }
        out
    }
}

#[cfg(test)]
mod failure_log_tests {
    use super::FailureLog;

    #[test]
    fn keeps_the_first_failure_when_the_streak_is_long() {
        let mut log = FailureLog::default();
        for i in 0..20 {
            log.push(i * 1000, false, &format!("fail {i}"));
        }
        assert_eq!(log.entries.len(), FailureLog::MAX_ENTRIES);
        assert_eq!(log.entries[0].2, "fail 0");
        assert_eq!(log.entries.last().unwrap().2, "fail 19");
    }

    #[test]
    fn summary_leads_with_the_last_error_and_lists_the_earlier_ones() {
        let mut log = FailureLog::default();
        log.push(12_000, false, "decoder configure (MediaCodec, c2.x.hevc): AMEDIA_ERROR_UNKNOWN");
        log.push(12_000, true, "decoder output (MediaCodec): -10000");
        let s = log.summarize("decoder output (MediaCodec): -10000", &super::StatsState::default());
        assert!(s.starts_with("decoder output (MediaCodec): -10000 | gave up after 2 failure(s)"), "{s}");
        assert!(s.contains("#1 at 12s: decoder configure (MediaCodec, c2.x.hevc)"), "{s}");
        assert!(!s.contains("#2"), "{s}");
    }
}

#[cfg(test)]
mod switch_plan_tests {
    use super::*;

    /// 4 s segments over 0..120 s.
    fn segs() -> Vec<Segment> {
        (0..30)
            .map(|i| {
                Segment::new(&String::new(), &String::new(), 0, 0, Some(i * 4000), Some(i * 4000 + 4000), Some(1000))
                    .unwrap()
            })
            .collect()
    }

    fn input(segments: &[Segment], pos_s: f64) -> SwitchPlanInput<'_> {
        SwitchPlanInput {
            segments,
            pos: Duration::from_secs_f64(pos_s),
            downloaded_to_ms: 0,
            old_downloading: false,
            at_buffer_end: false,
            keep_ahead_ms: None,
            moving_up: false,
            new_bandwidth_bps: 8_000_000,
            // A fast link: the lead rule does not move anything.
            download_bytes_per_sec: 100e6,
        }
    }

    fn at(index: usize) -> SwitchStart {
        SwitchStart::At { index, deferred: None }
    }

    #[test]
    fn plain_switch_takes_the_next_boundary() {
        let s = segs();
        // Picture at 9.5 s, in segment 2 (8..12): NEW starts at segment 3.
        assert_eq!(plan_switch_start(&input(&s, 9.5)), at(3));
        // In the last segment there is no next one.
        assert_eq!(plan_switch_start(&input(&s, 118.0)), at(29));
    }

    #[test]
    fn at_buffer_end_starts_where_the_download_stopped() {
        let s = segs();
        let i = SwitchPlanInput { at_buffer_end: true, downloaded_to_ms: 40_000, ..input(&s, 9.5) };
        assert_eq!(plan_switch_start(&i), at(10));
        // Unknown gauge: the next boundary.
        let i = SwitchPlanInput { at_buffer_end: true, ..input(&s, 9.5) };
        assert_eq!(plan_switch_start(&i), at(3));
        // An up-switch lets OLD finish the segment it is downloading.
        let i = SwitchPlanInput {
            at_buffer_end: true,
            downloaded_to_ms: 40_000,
            old_downloading: true,
            moving_up: true,
            ..input(&s, 9.5)
        };
        assert_eq!(plan_switch_start(&i), at(11));
        // A down-switch takes over that very segment (and abandons it).
        let i = SwitchPlanInput { moving_up: false, ..i };
        assert_eq!(plan_switch_start(&i), at(10));
        // Everything downloaded: nothing to switch.
        let i = SwitchPlanInput { at_buffer_end: true, downloaded_to_ms: 120_000, ..input(&s, 100.0) };
        assert_eq!(plan_switch_start(&i), SwitchStart::RestIsBuffered);
    }

    #[test]
    fn keep_ahead_splices_inside_the_buffer() {
        let s = segs();
        // Picture at 10 s, downloaded to 40 s, keep 20 s: 30 s falls inside
        // segment 7 (28..32), so the splice is the next boundary, segment 8.
        let i = SwitchPlanInput {
            at_buffer_end: true,
            downloaded_to_ms: 40_000,
            keep_ahead_ms: Some(20_000),
            ..input(&s, 10.0)
        };
        assert_eq!(plan_switch_start(&i), at(8));
        // A keep past the download frontier changes nothing.
        let i = SwitchPlanInput { keep_ahead_ms: Some(50_000), ..i };
        assert_eq!(plan_switch_start(&i), at(10));
    }

    #[test]
    fn an_up_switch_skips_a_boundary_it_cannot_make() {
        let s = segs();
        // 14 Mbps, 4 s segments = 7 MB; at 2 MB/s that is 3.5 s of download
        // (+ decrypt, × 1.3). The next boundary is 0.5 s away: one later.
        let i = SwitchPlanInput {
            moving_up: true,
            new_bandwidth_bps: 14_000_000,
            download_bytes_per_sec: 2e6,
            ..input(&s, 11.5)
        };
        match plan_switch_start(&i) {
            SwitchStart::At { index: 4, deferred: Some(d) } => {
                assert_eq!(d.lead, Duration::from_millis(500));
                assert!(d.needed > Duration::from_secs(4), "{:?}", d.needed);
            }
            other => panic!("{other:?}"),
        }
        // The same down-switch keeps the close boundary.
        let i = SwitchPlanInput { moving_up: false, ..i };
        assert_eq!(plan_switch_start(&i), at(3));
        // Bounded to one segment: the last segment cannot move further.
        let i = SwitchPlanInput { moving_up: true, ..input(&s, 115.5) };
        let i = SwitchPlanInput { new_bandwidth_bps: 14_000_000, download_bytes_per_sec: 2e6, ..i };
        assert_eq!(plan_switch_start(&i), at(29));
    }
}

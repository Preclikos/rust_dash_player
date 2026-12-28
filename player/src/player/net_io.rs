//! Download plumbing and the segment-level crypto glue: the download task,
//! CENC decryption (serial and parallel) and the small shared helpers.

use super::*;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Callback fired by `download_task` after each successful segment
/// download, passed the segment's end-PTS in milliseconds. Both
/// `video_play` and `audio_play` plug this in to push the
/// `Position.buffered_ahead_secs` gauge forward as media lands in the
/// local download buffer — rather than only when the decoder finally
/// gets around to producing a frame.
pub(super) type SegmentDoneCallback = Arc<dyn Fn(i64) + Send + Sync>;

/// How often a download sharing its budget with another pipeline's buffer
/// (`held_elsewhere`) checks whether room has opened.
const SHARED_BUDGET_POLL: Duration = Duration::from_millis(250);

/// Whether a download may fetch its next segment while another pipeline
/// still holds `held` segments of the same budget: when the queue is empty
/// (one segment always goes through, the swap waits for it) or when its
/// queue and the other buffer together leave room under `capacity`.
fn may_download_beside(queued: usize, held: usize, capacity: usize) -> bool {
    queued == 0 || queued + held < capacity
}

/// Resolves once `soft_end` has come down to `index` or below.
async fn soft_end_reaches(soft_end: &AtomicUsize, index: usize) {
    while soft_end.load(Ordering::Relaxed) > index {
        crate::rt::sleep(SHARED_BUDGET_POLL).await;
    }
}

/// How long one request is retried through a network outage (a Wi-Fi drop, a
/// train tunnel) before the pipeline gives up. `HttpClient::get` already does
/// ~3 short retries (~2 s); this is the outer cap.
/// `BufferConfig::network_outage_secs` (default 3 min) sets it; 30 s when the
/// pipeline runs without the player's stats (tests).
fn outage_tolerance(stats: Option<&StatsState>) -> Duration {
    stats
        .map(|s| s.network_outage_ms.load(Ordering::Relaxed))
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_secs(30))
}

/// Repeat `attempt` through a network outage of up to `total`: the rules of
/// [`download_task`] for a single request. A refusal (4xx) is given only
/// [`MAX_SEGMENT_REFUSALS`] retries.
async fn ride_out_outage<T, F, Fut>(
    total: Duration,
    stop: &Notify,
    stop_flag: &AtomicBool,
    what: &str,
    mut attempt: F,
) -> Result<T, Box<dyn Error + Send + Sync>>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, Box<dyn Error + Send + Sync>>>,
{
    let started = crate::rt::Instant::now();
    let mut backoff = Duration::from_millis(500);
    let mut refusals: u32 = 0;
    loop {
        let stopped = || format!("{what}: stopped").into();
        if stop_flag.load(Ordering::Relaxed) {
            return Err(stopped());
        }
        let error = tokio::select! {
            res = attempt() => match res {
                Ok(v) => return Ok(v),
                Err(e) => e,
            },
            _ = stop.notified() => return Err(stopped()),
        };
        if client_error_status(error.as_ref()).is_some() {
            refusals += 1;
            backoff = backoff.max(REFUSAL_BACKOFF);
        }
        if refusals > MAX_SEGMENT_REFUSALS || started.elapsed() + backoff > total {
            return Err(crate::net::with_context(what, error.as_ref()));
        }
        log::warn!("[dl] {what} failed, retrying in {backoff:?}: {error}");
        tokio::select! {
            _ = crate::rt::sleep(backoff) => {}
            _ = stop.notified() => return Err(stopped()),
        }
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

/// Fetch a track's init segment. With `ride_out` an outage is waited out like
/// for the media segments right behind it; without it the first failure
/// counts (an ABR switch: the running quality simply plays on).
#[allow(clippy::too_many_arguments)]
pub(super) async fn download_init(
    segment: &Segment,
    what: &str,
    http: &HttpClient,
    stats: &StatsState,
    stop: &Notify,
    stop_flag: &AtomicBool,
    ride_out: bool,
) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    let total = if ride_out { outage_tolerance(Some(stats)) } else { Duration::ZERO };
    let init = ride_out_outage(total, stop, stop_flag, what, || {
        segment.download(http, RequestKind::InitSegment)
    })
    .await?;
    Ok(init.data)
}

pub(super) async fn download_task(
    segments: Vec<Segment>,
    start_index: usize,
    segment_sender: Sender<DataSegment>,
    stop: Arc<Notify>,
    stop_flag: Arc<AtomicBool>,
    http: Arc<HttpClient>,
    stats: Option<Arc<StatsState>>,
    // Which debug-HUD counters this pipeline feeds.
    track: crate::debug::Track,
    on_segment_done: Option<SegmentDoneCallback>,
    // Upper-exclusive segment index. Default `usize::MAX` means "no soft
    // limit, run to natural EOF". The supervisor lowers this on ABR
    // swaps so the OLD pipeline drains its already-downloaded tail
    // cleanly (segments < new_start) while the NEW pipeline downloads
    // from new_start in parallel — no PTS overlap because the two
    // ranges are disjoint, and av_sync sees a continuous frame stream.
    soft_end_exclusive: Arc<AtomicUsize>,
    // Segments of this track still buffered in ANOTHER pipeline ahead of the
    // playhead, counted against this channel's capacity (see the wait
    // below). `None` = only this pipeline's own queue counts.
    held_elsewhere: Option<Arc<AtomicUsize>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let segment_retry_total = outage_tolerance(stats.as_deref());
    let refill_at = stats
        .as_ref()
        .map(|s| s.buffer_refill_at.load(Ordering::Relaxed))
        .unwrap_or(0);

    let segment_slice = &segments[..];
    // Set when a segment was abandoned after segment_retry_total — turned
    // into this task's Err below (natural completion / stop / soft-end /
    // receiver-drop all stay Ok).
    let mut gave_up: Option<Box<dyn Error + Send + Sync>> = None;
    // Why this task ended, for the end trace a premature end reports.
    let mut end_reason = "all segments downloaded";
    let mut end_index = segment_slice.len();
    for i in start_index..segment_slice.len() {
        end_index = i;
        // A dropped receiver means the consumer (this pipeline's decode side) is
        // gone — a rebuild/ABR swap tore it down. Stop immediately; this is not
        // a network failure and must NOT hit the retry path, or an orphaned
        // downloader spams "downstream receiver dropped" for 30 s and wedges the
        // rebuild (see ABR_REBUILD_ORPHANED_DOWNLOADER handoff).
        if stop_flag.load(Ordering::Relaxed) || segment_sender.is_closed() {
            end_reason = if segment_sender.is_closed() { "receiver closed" } else { "stop flag" };
            break;
        }
        // Soft end: supervisor sets this to the NEW pipeline's start
        // index on an ABR swap so the OLD pipeline exits naturally at
        // the swap boundary instead of needing a hard stop_flag.
        // Re-read every iteration so an in-flight swap takes effect
        // promptly.
        if i >= soft_end_exclusive.load(Ordering::Relaxed) {
            end_reason = "soft end";
            log::debug!(
                "[dl] soft end at segment {} reached (limit={}); pipeline draining for swap",
                i,
                soft_end_exclusive.load(Ordering::Relaxed),
            );
            break;
        }
        // An ABR switch that splices at the end of OLD's buffer prefetches NEW
        // while OLD's downloaded tail still plays. The two together are the
        // buffer: NEW downloads only while its own queue plus OLD's remaining
        // segments stay under the capacity, so the switch neither doubles
        // the memory nor the media held ahead. One segment always goes
        // through - the swap waits for it (the prime).
        if let Some(held) = &held_elsewhere {
            loop {
                let queued = segment_sender.max_capacity() - segment_sender.capacity();
                if may_download_beside(queued, held.load(Ordering::Relaxed), segment_sender.max_capacity()) {
                    break;
                }
                tokio::select! {
                    _ = crate::rt::sleep(SHARED_BUDGET_POLL) => {}
                    _ = stop.notified() => break,
                }
                if stop_flag.load(Ordering::Relaxed) || segment_sender.is_closed() {
                    break;
                }
            }
            if stop_flag.load(Ordering::Relaxed) || segment_sender.is_closed() {
                break;
            }
        }
        // Refill hysteresis (BufferConfig::min_secs): once the queue to the
        // decoder is full, wait until it drains below the refill mark before
        // downloading again, instead of topping it up segment by segment.
        // Continuous filling (the default) skips this: the full channel's
        // send already paces the download.
        if refill_at > 0 && segment_sender.capacity() == 0 {
            log::debug!("[dl] buffer full at segment {}, waiting to refill", i);
            while segment_sender.max_capacity() - segment_sender.capacity() >= refill_at {
                tokio::select! {
                    _ = crate::rt::sleep(Duration::from_millis(250)) => {}
                    _ = stop.notified() => break,
                }
                if stop_flag.load(Ordering::Relaxed) || segment_sender.is_closed() {
                    break;
                }
            }
        }
        let seg = &segment_slice[i];
        let mut backoff = Duration::from_millis(500);
        // Outer retry loop: keep trying the same segment until it
        // succeeds, the user stops playback, the seek target changes,
        // or `segment_retry_total` elapses: a Wi-Fi blip rides through
        // and only a real, extended outage ends the pipeline.
        let retry_started = Instant::now();
        let mut should_break = false;
        let mut last_err: Option<Box<dyn Error + Send + Sync>> = None;
        // Refusals (4xx) of this segment so far; see `client_error_status`.
        let mut refusals: u32 = 0;
        loop {
            // stop, or the receiver vanished (pipeline torn down) → terminate,
            // never retry a dropped channel.
            if stop_flag.load(Ordering::Relaxed) || segment_sender.is_closed() {
                should_break = true;
                break;
            }
            if retry_started.elapsed() > segment_retry_total {
                log::error!(
                    "[dl] segment {} gave up after {:?} of retries: {}",
                    i,
                    segment_retry_total,
                    last_err
                        .as_ref()
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "(no error captured)".to_string())
                );
                // Surface the give-up as an error. Returning Ok here made an
                // extended outage indistinguishable from natural EOF: the
                // decoder drained, the pipeline exited cleanly, the video
                // supervisor saw "natural EOF" (no retry, no Error event)
                // and av_sync emitted a fake EndOfStream — the consumer
                // kicked the user out of playback and marked the title
                // watched. An Err instead routes through the supervisor's
                // bounded retry and, on exhaustion, PlayerEvent::Error.
                gave_up = Some(
                    last_err
                        .take()
                        .unwrap_or_else(|| "segment retries exhausted".into()),
                );
                should_break = true;
                break;
            }
            let sender = segment_sender.clone();
            let outcome = tokio::select! {
                res = download_and_queue(i, seg, sender, &http, stats.as_ref(), track) => Some(res),
                _ = stop.notified() => None,
                // A switch that takes over at this very segment: the rest
                // of the download is NEW's, and finishing it here would
                // only take the link away from NEW.
                _ = soft_end_reaches(&soft_end_exclusive, i) => {
                    log::debug!("[dl] segment {} abandoned: a switch takes over here", i);
                    None
                }
            };
            match outcome {
                Some(Ok(())) => {
                    log::debug!("[dl] produced segment {}", i);
                    if let Some(cb) = &on_segment_done {
                        cb(seg.end_time().as_millis() as i64);
                    }
                    break;
                }
                Some(Err(e)) => {
                    // Receiver dropped mid-send = consumer gone, not a transport
                    // error. Stop now instead of retrying (the SendError-loop wedge).
                    if segment_sender.is_closed() {
                        log::debug!("[dl] segment {} receiver gone — stopping (pipeline torn down)", i);
                        should_break = true;
                        break;
                    }
                    // A refused request (4xx) does not heal like a network
                    // blip: retrying it for the whole outage window sent
                    // ~35 requests per dead URL, and the server's ban rules
                    // count distinct refused paths. A couple of retries (an
                    // expired link can come back renewed), then give up.
                    if let Some(status) = client_error_status(e.as_ref()) {
                        refusals += 1;
                        if refusals > MAX_SEGMENT_REFUSALS {
                            log::error!("[dl] segment {} refused (http {}) {} times, giving up", i, status, refusals);
                            gave_up = Some(e);
                            should_break = true;
                            break;
                        }
                        backoff = backoff.max(REFUSAL_BACKOFF);
                    }
                    log::warn!(
                        "[dl] segment {} failed, retrying in {:?}: {}",
                        i, backoff, e
                    );
                    if let Some(s) = &stats {
                        s.debug.track(track).retries.fetch_add(1, Ordering::Relaxed);
                        s.debug.log("net", format!("{track:?} segment {i} failed, retry in {backoff:?}: {e}"));
                    }
                    last_err = Some(e);
                    tokio::select! {
                        _ = crate::rt::sleep(backoff) => {}
                        _ = stop.notified() => {
                            should_break = true;
                            break;
                        }
                    }
                    // Capped at 5 s (ExoPlayer's retry cap): once the network is
                    // back, the next attempt is never more than 5 s away.
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                }
                None => {
                    should_break = true;
                    break;
                }
            }
        }
        // net_stall is accumulated inside download_and_queue from the actual
        // network time vs the segment's media duration (see there). It must NOT
        // be measured from `started.elapsed()` here: that wall span includes the
        // time `send()` blocks on a FULL channel — i.e. it spikes precisely when
        // the buffer is HEALTHY/full (backpressure), which flashed the host's
        // loading spinner periodically during otherwise-fine playback.
        if should_break {
            end_reason = if gave_up.is_some() {
                "gave up"
            } else if segment_sender.is_closed() {
                "receiver closed"
            } else if stop_flag.load(Ordering::Relaxed) {
                "stop flag"
            } else {
                "stop notified or switch took over"
            };
            break;
        }
    }
    if end_reason == "all segments downloaded" {
        end_index = segment_slice.len();
    }
    if let Some(s) = &stats {
        s.debug.log(
            "end",
            format!(
                "{track:?} download ended: {end_reason} at seg {end_index}/{} (from {start_index})",
                segment_slice.len()
            ),
        );
    }
    if let Some(e) = gave_up {
        return Err(crate::net::with_context(
            format!("segment download gave up after {segment_retry_total:?}"),
            e.as_ref(),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub(super) struct DataSegment {
    pub(super) id: usize,
    pub(super) data: bytes::Bytes,
}

pub(super) fn log_task_result<T, E: std::fmt::Display>(
    name: &str,
    result: Result<Result<T, E>, crate::rt::JoinError>,
) {
    match result {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => log::error!("{}: {}", name, e),
        Err(e) => log::error!("{}: join error: {}", name, e),
    }
}

/// Parse the `tenc` box from a track's init segment and, if the track is
/// CENC-encrypted, resolve its content key up front (async — possibly via a
/// `LicenseResolver`) so the per-sample `decrypt_sample` stays sync on the hot
/// path. Returns `None` for a clear track. `label` ("video"/"audio") only
/// flavours the log lines and the error text.
/// Prefix of a pipeline error caused by the `LicenseResolver`; the supervisor
/// keys on it to report `PlayerErrorKind::LicenseResolver` instead of
/// `Decoder`, and to give up at once (a refused licence does not heal on a
/// pipeline rebuild).
pub(super) const LICENSE_ERROR_PREFIX: &str = "license resolve (";

/// The error kind a failed pipeline reports: the licence when `detail` says
/// it was refused, else what failed the request when a download gave up
/// (`request`), else the decoder.
pub(super) fn pipeline_error_kind(detail: &str, request: Option<PlayerErrorKind>) -> PlayerErrorKind {
    if detail.starts_with(LICENSE_ERROR_PREFIX) {
        PlayerErrorKind::LicenseResolver
    } else {
        request.unwrap_or(PlayerErrorKind::Decoder)
    }
}

pub(crate) async fn setup_track_crypto(
    init_data: &[u8],
    decryptor: Option<Arc<dyn Decryptor>>,
    label: &str,
) -> Result<Option<TrackCrypto>, Box<dyn Error + Send + Sync>> {
    let tenc = match parse_tenc(init_data) {
        Some(t) => t,
        None => {
            log::info!("{}: clear (no tenc box)", label);
            return Ok(None);
        }
    };

    log::info!(
        "{}: CENC encrypted, KID={} iv_size={}",
        label,
        kid_short(&tenc.default_kid),
        tenc.default_iv_size
    );
    let dec = decryptor.ok_or_else(|| -> Box<dyn Error + Send + Sync> {
        format!(
            "{} track is CENC-encrypted but no decryptor configured \
             (call Player::set_clearkey or set_license_resolver)",
            label
        )
        .into()
    })?;
    dec.ensure_key_for(tenc.default_kid)
        .await
        .map_err(|e| -> Box<dyn Error + Send + Sync> {
            format!("{LICENSE_ERROR_PREFIX}{} kid={}): {}", label, kid_short(&tenc.default_kid), e).into()
        })?;
    Ok(Some(TrackCrypto {
        decryptor: dec,
        kid: tenc.default_kid,
        iv_size: tenc.default_iv_size as usize,
    }))
}

/// Below this, the thread hand-off costs more than the decryption saves.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(super) const PARALLEL_DECRYPT_MIN_BYTES: usize = 2 * 1024 * 1024;

/// Decrypt one sample, honouring the "clear sample inside an encrypted senc"
/// cases that CENC allows. Shared by the serial and parallel paths so they can
/// never disagree about what counts as clear.
pub(super) fn decrypt_one_sample(
    tc: &TrackCrypto,
    entry: &crate::crypto::SencEntry,
    sample: &mut [u8],
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // IV all-zeros with no subsamples, or subsamples that encrypt nothing,
    // both mean the sample is in the clear. Applying a keystream anyway would
    // corrupt it — CTR with IV=0 still XORs against a real keystream.
    let iv_is_zero = entry.iv.iter().all(|&b| b == 0);
    let no_encrypted_bytes =
        !entry.subsamples.is_empty() && entry.subsamples.iter().all(|&(_, enc)| enc == 0);
    if iv_is_zero || no_encrypted_bytes {
        return Ok(());
    }
    tc.decryptor
        .decrypt_sample(&tc.kid, &entry.iv, sample, &entry.subsamples)
}

/// Split the segment into `workers` contiguous groups of samples and decrypt
/// them concurrently.
///
/// The split is by BYTES, not by sample count: sample sizes within a GOP vary
/// by an order of magnitude (an IDR against a B-frame), so an even count would
/// leave one worker holding most of the work.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(super) fn decrypt_samples_parallel(
    data_vec: &mut [u8],
    tc: &TrackCrypto,
    sample_ranges: &[(usize, usize)],
    senc_entries: &[crate::crypto::SencEntry],
    workers: usize,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let pairs: Vec<(&(usize, usize), &crate::crypto::SencEntry)> =
        sample_ranges.iter().zip(senc_entries.iter()).collect();
    let total: usize = pairs.iter().map(|(r, _)| r.1).sum();
    let per_worker = total / workers + 1;

    // Group boundaries, then turn them into disjoint &mut slices.
    let mut groups: Vec<&[(&(usize, usize), &crate::crypto::SencEntry)]> = Vec::new();
    let mut start = 0usize;
    let mut acc = 0usize;
    for i in 0..pairs.len() {
        acc += pairs[i].0 .1;
        let last = i + 1 == pairs.len();
        if acc >= per_worker || last {
            groups.push(&pairs[start..i + 1]);
            start = i + 1;
            acc = 0;
        }
    }

    // Validate the assumption the split rests on BEFORE splitting anything:
    // samples ascending, non-overlapping, inside the buffer. If a segment ever
    // breaks it, say so and let the caller stay serial rather than guess.
    let mut watermark = 0usize;
    for (r, _) in &pairs {
        if r.0 < watermark || r.0 + r.1 > data_vec.len() {
            return Err("sample offsets are not ascending; cannot split safely".into());
        }
        watermark = r.0 + r.1;
    }

    let mut rest: &mut [u8] = data_vec;
    let mut consumed = 0usize;
    let mut chunks: Vec<(&mut [u8], usize, &[(&(usize, usize), &crate::crypto::SencEntry)])> =
        Vec::with_capacity(groups.len());
    for (gi, group) in groups.iter().enumerate() {
        if group.is_empty() {
            continue;
        }
        let group_end = group.last().map(|(r, _)| r.0 + r.1).unwrap_or(consumed);
        let take_to = if gi + 1 == groups.len() {
            rest.len()
        } else {
            group_end - consumed
        };
        let (mine, tail) = rest.split_at_mut(take_to);
        chunks.push((mine, consumed, group));
        consumed += take_to;
        rest = tail;
    }

    std::thread::scope(|scope| {
        let handles: Vec<_> = chunks
            .into_iter()
            .map(|(buf, base, group)| {
                scope.spawn(move || -> Result<(), String> {
                    for ((offset, size), entry) in group.iter().copied() {
                        let a = offset - base;
                        let b = a + size;
                        if b > buf.len() {
                            return Err(format!("sample {a}..{b} outside its chunk"));
                        }
                        decrypt_one_sample(tc, entry, &mut buf[a..b]).map_err(|e| e.to_string())?;
                    }
                    Ok(())
                })
            })
            .collect();
        for h in handles {
            match h.join() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err::<(), Box<dyn Error + Send + Sync>>(e.into()),
                Err(_) => return Err("decrypt worker panicked".into()),
            }
        }
        Ok(())
    })
}

/// A segment's decrypt or preparation taking longer than this gets a debug
/// line saying where the time went.
pub(super) const SLOW_PREPARE_LOG_MS: u128 = 30;

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(super) fn decrypt_segment_in_place(
    data_vec: &mut [u8],
    track_crypto: Option<&TrackCrypto>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let tc = match track_crypto {
        Some(t) => t,
        None => return Ok(()),
    };
    crate::crypto::log_aes_capability();

    // No senc box = this segment is clear, even though the track's `tenc`
    // box advertises encryption. Common Encryption explicitly supports
    // mixed-protection tracks — some samples / segments in the clear,
    // others encrypted with the cached KID. Skipping decryption is the
    // correct behaviour here; treating it as fatal stalled playback the
    // first time a clear segment landed.
    let senc_entries = match parse_senc(data_vec, tc.iv_size) {
        Some(e) => e,
        None => {
            log::debug!(
                "[crypto] no senc in segment — treating as clear (track kid={})",
                kid_short(&tc.kid)
            );
            return Ok(());
        }
    };

    let t_ranges = Instant::now();
    let sample_ranges: Vec<(usize, usize)> = mp4_sample_table(&data_vec[..])?
        .into_iter()
        .map(|(offset, size, _pts, _timescale)| (offset, size))
        .collect();

    let ranges_ms = t_ranges.elapsed().as_millis();
    let t_aes = Instant::now();

    // Spread the samples across cores when there is enough work to pay for the
    // threads. Samples are disjoint and in ascending offset order, so the
    // buffer can be split into per-worker slices with `split_at_mut` — no
    // unsafe aliasing, each worker owns its bytes outright.
    //
    // Worth it mainly where AES has no hardware backend (32-bit ARM, ~10 MiB/s)
    // and a 4K segment costs ~0.7 s single-threaded; with hardware AES the
    // whole segment is a few ms and the split simply never triggers.
    let total_bytes = sample_ranges.iter().map(|&(_, sz)| sz).sum::<usize>();
    let workers = if total_bytes >= PARALLEL_DECRYPT_MIN_BYTES && sample_ranges.len() > 1 {
        std::thread::available_parallelism()
            .map(|n| n.get().min(4))
            .unwrap_or(1)
    } else {
        1
    };
    if workers > 1 {
        match decrypt_samples_parallel(data_vec, tc, &sample_ranges, &senc_entries, workers) {
            Ok(()) => {
                log::debug!(
                    "[crypto] {} samples over {} threads, senc+ranges {}ms, aes {}ms ({} KiB)",
                    sample_ranges.len(),
                    workers,
                    ranges_ms,
                    t_aes.elapsed().as_millis(),
                    total_bytes / 1024
                );
                return Ok(());
            }
            Err(e) => {
                // Only the layout check refuses; a real cipher failure would
                // have failed serially too. Fall through rather than fail.
                log::debug!("[crypto] parallel decrypt declined ({e}); doing it serially");
            }
        }
    }

    let mut enc_bytes = 0usize;
    let mut spans = 0usize;
    for ((offset, size), entry) in sample_ranges.iter().zip(senc_entries.iter()) {
        let end = offset + size;
        if end > data_vec.len() {
            continue;
        }
        // Per-sample "clear" entries also exist within an encrypted senc:
        //   - IV all-zeros AND no subsamples → sample is clear
        //   - subsamples list present but every entry has encrypted=0
        // In both cases applying the keystream is a no-op anyway (CTR with
        // IV=0 still XORs against a real keystream, breaking the data), so
        // we must detect and skip.
        let iv_is_zero = entry.iv.iter().all(|&b| b == 0);
        let no_encrypted_bytes = !entry.subsamples.is_empty()
            && entry.subsamples.iter().all(|&(_, enc)| enc == 0);
        if iv_is_zero || no_encrypted_bytes {
            continue;
        }
        if entry.subsamples.is_empty() {
            enc_bytes += end - offset;
            spans += 1;
        } else {
            enc_bytes += entry.subsamples.iter().map(|&(_, e)| e as usize).sum::<usize>();
            spans += entry.subsamples.len();
        }
        tc.decryptor
            .decrypt_sample(&tc.kid, &entry.iv, &mut data_vec[*offset..end], &entry.subsamples)?;
    }
    let aes_ms = t_aes.elapsed().as_millis();
    // Debug log: the bytes actually fed to AES and how many spans they came
    // in, so a slow cipher and a badly fed one can be told apart.
    if aes_ms + ranges_ms > SLOW_PREPARE_LOG_MS {
        log::debug!(
            "[crypto] {} samples, senc+ranges {}ms, aes {}ms over {} spans / {} KiB encrypted \
             ({:.0} MiB/s)",
            sample_ranges.len(),
            ranges_ms,
            aes_ms,
            spans,
            enc_bytes / 1024,
            if aes_ms > 0 {
                enc_bytes as f64 / (aes_ms as f64 / 1000.0) / (1024.0 * 1024.0)
            } else {
                0.0
            }
        );
    }
    Ok(())
}

/// Browser twin of [`decrypt_segment_in_place`]: same senc / sample-table
/// walk, but yields to the event loop every [`COOP_DECRYPT_CHUNK`] bytes of
/// ciphertext. There is no blocking thread to hide the AES on — software
/// AES in wasm runs ~30 MiB/s, so a 5 MiB segment decrypted in one go would
/// block the main thread (audio callbacks, WebCodecs output, rendering) for
/// ~170 ms at every segment boundary. Chunked, each slice is a few ms.
#[cfg(target_arch = "wasm32")]
pub(crate) async fn decrypt_segment_in_place_cooperative(
    data_vec: &mut [u8],
    track_crypto: Option<&TrackCrypto>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let tc = match track_crypto {
        Some(t) => t,
        None => return Ok(()),
    };
    crate::crypto::log_aes_capability();
    let senc_entries = match parse_senc(data_vec, tc.iv_size) {
        Some(e) => e,
        None => {
            log::debug!(
                "[crypto] no senc in segment — treating as clear (track kid={})",
                kid_short(&tc.kid)
            );
            return Ok(());
        }
    };
    let sample_ranges: Vec<(usize, usize)> = mp4_sample_table(&data_vec[..])?
        .into_iter()
        .map(|(offset, size, _pts, _timescale)| (offset, size))
        .collect();

    // WebCrypto when the key material is ours to hand over (ClearKey) and
    // the segment is big enough for the promise round-trips to pay off:
    // the AES then runs on the browser's crypto pool with hardware
    // acceleration and the main thread only gathers/scatters bytes.
    // A platform-held key (wrapped licence → non-extractable WebCrypto key)
    // has no software path at all, whatever the segment size.
    let total_bytes: usize = sample_ranges.iter().map(|&(_, sz)| sz).sum();
    let platform = tc.decryptor.has_platform_key(&tc.kid);
    let raw = tc.decryptor.raw_key(&tc.kid);
    if platform || (total_bytes >= WEBCRYPTO_MIN_BYTES && raw.is_some()) {
        let t_wc = Instant::now();
        match crate::crypto_web::decrypt_samples(data_vec, &tc.kid, raw.as_ref(), &sample_ranges, &senc_entries).await {
            Ok(()) => {
                log::debug!(
                    "[crypto] {} samples via WebCrypto in {}ms ({} KiB)",
                    sample_ranges.len(),
                    t_wc.elapsed().as_millis(),
                    total_bytes / 1024
                );
                return Ok(());
            }
            Err(e) if platform => {
                return Err(format!("WebCrypto decrypt failed for a platform-held key: {e}").into());
            }
            Err(e) => {
                // Not a secure context, or the browser refused: software
                // AES below still gets the segment out.
                log::warn!("[crypto] WebCrypto decrypt failed ({e}); falling back to software AES");
            }
        }
    }

    let t_aes = Instant::now();
    let mut since_yield = 0usize;
    let mut slices = 0usize;
    for ((offset, size), entry) in sample_ranges.iter().zip(senc_entries.iter()) {
        let end = offset + size;
        if end > data_vec.len() {
            continue;
        }
        decrypt_one_sample(tc, entry, &mut data_vec[*offset..end])?;
        since_yield += size;
        if since_yield >= COOP_DECRYPT_CHUNK {
            since_yield = 0;
            slices += 1;
            crate::rt::cooperative_yield().await;
        }
    }
    let aes_ms = t_aes.elapsed().as_millis();
    if aes_ms > 30 {
        log::debug!(
            "[crypto] {} samples, aes {}ms in {} cooperative slices ({} KiB)",
            sample_ranges.len(),
            aes_ms,
            slices + 1,
            data_vec.len() / 1024
        );
    }
    Ok(())
}

/// Ciphertext per event-loop turn in the cooperative decrypt: ~8 ms of
/// software AES on wasm, well under one audio callback period.
#[cfg(target_arch = "wasm32")]
const COOP_DECRYPT_CHUNK: usize = 256 * 1024;

/// Below this, a segment (audio: ~130 KiB per 5 s) is cheaper to decrypt
/// in software than through one WebCrypto promise per sample.
#[cfg(target_arch = "wasm32")]
const WEBCRYPTO_MIN_BYTES: usize = 512 * 1024;

/// Build a `TrackInfo` snapshot from a video representation. Used by
/// `TrackChanged` events on both user-driven and ABR-driven switches.
pub(super) fn video_track_info(repr: &VideoRepresentation) -> TrackInfo {
    TrackInfo {
        representation_id: repr.id,
        codec: repr.codec_short().to_string(),
        bitrate_bps: repr.bandwidth,
        width: Some(repr.width),
        height: Some(repr.height),
        fps: None,
        channels: None,
        sample_rate_hz: None,
        language: None,
        label: repr.label(),
        hdr10: repr.is_hdr10(),
        dolby_vision: repr.is_dolby_vision(),
    }
}

/// Build a `TrackInfo` snapshot from an audio representation. The language
/// lives on the adaptation, not the representation, so the caller passes it.
pub(super) fn audio_track_info(
    adaptation: &AudioAdaptation,
    repr: &AudioRepresentation,
) -> TrackInfo {
    TrackInfo {
        representation_id: repr.id,
        codec: repr.codec_short().to_string(),
        bitrate_bps: repr.bandwidth,
        width: None,
        height: None,
        fps: None,
        channels: repr.channels(),
        sample_rate_hz: Some(repr.audio_sampling_rate),
        language: adaptation.language().map(str::to_string),
        label: repr.label(),
        hdr10: false,
        dolby_vision: false,
    }
}

/// Build a `TrackInfo` snapshot from a subtitle representation.
pub(super) fn text_track_info(repr: &crate::tracks::text::TextRepresentation) -> TrackInfo {
    TrackInfo {
        representation_id: repr.id,
        codec: repr.codec_short().to_string(),
        bitrate_bps: repr.bandwidth,
        width: None,
        height: None,
        fps: None,
        channels: None,
        sample_rate_hz: None,
        language: None,
        label: repr.label(),
        hdr10: false,
        dolby_vision: false,
    }
}

pub(super) fn find_segment_index(segments: &[Segment], target: Duration) -> usize {
    if segments.is_empty() {
        return 0;
    }
    for (i, seg) in segments.iter().enumerate() {
        if seg.end_time() > target {
            return i;
        }
    }
    segments.len() - 1
}

/// Marks a video segment download as in flight in the stats while alive,
/// with the bytes in so far.
struct InFlight<'a> {
    stats: &'a StatsState,
    received: Arc<AtomicU64>,
}

impl<'a> InFlight<'a> {
    fn start(stats: &'a StatsState) -> Self {
        let received = Arc::new(AtomicU64::new(0));
        *stats.video_download_in_flight.lock().unwrap() = Some((Instant::now(), Arc::clone(&received)));
        Self { stats, received }
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        let mut slot = self.stats.video_download_in_flight.lock().unwrap();
        // During a switch OLD and NEW both download; clear only our own.
        if slot.as_ref().is_some_and(|(_, r)| Arc::ptr_eq(r, &self.received)) {
            *slot = None;
        }
    }
}

pub(super) async fn download_and_queue(
    index: usize,
    segment: &Segment,
    sender: Sender<DataSegment>,
    http: &HttpClient,
    stats: Option<&Arc<StatsState>>,
    track: crate::debug::Track,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // The video download in flight, for the ABR engine; cleared however
    // the download ends (done, failed, or dropped by a stop or a soft end).
    let in_flight = match (stats, track) {
        (Some(s), crate::debug::Track::Video) => Some(InFlight::start(s)),
        _ => None,
    };
    let downloaded = match &in_flight {
        Some(f) => segment.download_bytes_with_progress(http, RequestKind::Segment, &f.received).await,
        None => segment.download_bytes(http, RequestKind::Segment).await,
    };
    drop(in_flight);
    let (dl_data, dl_elapsed) = downloaded.map_err(|e| crate::net::with_context("segment download", e.as_ref()))?;
    if let Some(s) = stats {
        // Video only: see `BandwidthEstimator` on why audio skews it.
        if matches!(track, crate::debug::Track::Video) {
            let est = s.bandwidth_estimator.lock().unwrap().sample(dl_data.len(), dl_elapsed);
            if let Some(bps) = est {
                s.bandwidth_bps_estimate.store(bps, Ordering::Relaxed);
            }
        }
        s.bandwidth_bytes_total
            .fetch_add(dl_data.len() as u64, Ordering::Relaxed);
        // net_stall = how much SLOWER than realtime this segment downloaded.
        // A large segment that arrives in ~its own media duration is keeping
        // pace (no stall); only download time BEYOND that means the link can't
        // sustain the bitrate and the buffer is draining toward a real rebuffer.
        // Measured from the network time (`dl_elapsed`) only — NOT the wall span
        // that includes `send()` blocking on a full channel (healthy buffer
        // backpressure), which is what made this spike during fine playback.
        let dl_ms = dl_elapsed.as_millis() as u64;
        let seg_ms = segment
            .end_time()
            .saturating_sub(segment.start_time())
            .as_millis() as u64;
        if dl_ms > seg_ms {
            s.net_stall_ms.fetch_add(dl_ms - seg_ms, Ordering::Relaxed);
        }
    }
    let data_segment = DataSegment {
        id: index,
        data: dl_data,
    };
    let (bytes, media_ms) = (
        data_segment.data.len() as u64,
        segment.end_time().saturating_sub(segment.start_time()).as_millis() as u64,
    );
    if let Err(e) = sender.send(data_segment).await {
        return Err(format!("downstream receiver dropped: {:?}", e).into());
    }
    // Debug HUD, once per segment: what arrived and how full the queue to the
    // decoder is right after it went in.
    if let Some(s) = stats {
        let t = s.debug.track(track);
        t.segments.fetch_add(1, Ordering::Relaxed);
        t.last_index.store(index as u64, Ordering::Relaxed);
        t.last_kib.store(bytes / 1024, Ordering::Relaxed);
        t.last_download_ms.store(dl_elapsed.as_millis() as u64, Ordering::Relaxed);
        t.last_media_ms.store(media_ms, Ordering::Relaxed);
        t.capacity.store(sender.max_capacity() as u64, Ordering::Relaxed);
        t.queued.store((sender.max_capacity() - sender.capacity()) as u64, Ordering::Relaxed);
    }
    Ok(())
}

/// Retries of one segment after the server refused it (4xx).
const MAX_SEGMENT_REFUSALS: u32 = 2;
/// The least wait before retrying a refused segment.
const REFUSAL_BACKOFF: Duration = Duration::from_secs(2);

/// The status of a refusal that retrying will not fix: a 4xx other than the
/// timeouts and "slow down" ones (408, 425, 429), which the HTTP client
/// already retries itself.
pub(super) fn client_error_status(e: &(dyn Error + 'static)) -> Option<u16> {
    match crate::net::request_error_kind(e)? {
        PlayerErrorKind::Http { status } if (400..500).contains(&status) && !matches!(status, 408 | 425 | 429) => {
            Some(status)
        }
        _ => None,
    }
}

#[cfg(test)]
mod refusal_tests {
    use super::client_error_status;
    use crate::net::{BoxError, RequestError};
    use crate::PlayerErrorKind;

    fn refused(status: u16) -> BoxError {
        Box::new(RequestError::new(PlayerErrorKind::Http { status }, format!("http {status}")))
    }

    #[test]
    fn refusals_are_4xx_but_not_the_retryable_ones() {
        assert_eq!(client_error_status(refused(404).as_ref()), Some(404));
        assert_eq!(client_error_status(refused(400).as_ref()), Some(400));
        assert_eq!(client_error_status(refused(429).as_ref()), None);
        assert_eq!(client_error_status(refused(408).as_ref()), None);
        assert_eq!(client_error_status(refused(503).as_ref()), None);
        let refused_connection: BoxError = Box::new(RequestError::new(PlayerErrorKind::Network, "connection refused"));
        assert_eq!(client_error_status(refused_connection.as_ref()), None);
        // Wrapped on its way up, it is still the same refusal.
        let wrapped = crate::net::with_context("segment download", refused(403).as_ref());
        assert_eq!(client_error_status(wrapped.as_ref()), Some(403));
        // A message that only mentions a status is not one.
        let text: BoxError = "decoder said http 404".into();
        assert_eq!(client_error_status(text.as_ref()), None);
    }
}

#[cfg(test)]
mod shared_budget_tests {
    use super::may_download_beside;

    #[test]
    fn the_first_segment_always_goes_through() {
        assert!(may_download_beside(0, 10, 5));
    }

    #[test]
    fn both_buffers_share_the_capacity() {
        assert!(may_download_beside(1, 3, 5));
        assert!(!may_download_beside(2, 3, 5));
        assert!(!may_download_beside(1, 10, 5));
        // OLD played out: only NEW's own queue counts.
        assert!(may_download_beside(4, 0, 5));
    }
}

#[cfg(test)]
mod outage_tests {
    use super::*;
    use crate::net::RequestError;
    use std::cell::Cell;

    const TOTAL: Duration = Duration::from_secs(60);

    #[tokio::test(start_paused = true)]
    async fn a_short_outage_is_waited_out() {
        let calls = Cell::new(0);
        let res = ride_out_outage(TOTAL, &Notify::new(), &AtomicBool::new(false), "init", || {
            calls.set(calls.get() + 1);
            let n = calls.get();
            async move { if n < 5 { Err("no route".into()) } else { Ok(n) } }
        })
        .await;
        assert_eq!(res.unwrap(), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_outage_and_a_switch_give_up() {
        for (total, at_most) in [(TOTAL, 60), (Duration::ZERO, 0)] {
            let t0 = crate::rt::Instant::now();
            let res: Result<(), _> =
                ride_out_outage(total, &Notify::new(), &AtomicBool::new(false), "init", || async {
                    Err("no route".into())
                })
                .await;
            assert!(res.unwrap_err().to_string().contains("no route"));
            assert!(t0.elapsed() <= Duration::from_secs(at_most), "{:?}", t0.elapsed());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_is_not_repeated_for_minutes() {
        let calls = Cell::new(0);
        let res: Result<(), _> =
            ride_out_outage(TOTAL, &Notify::new(), &AtomicBool::new(false), "init", || {
                calls.set(calls.get() + 1);
                async { Err(RequestError::new(PlayerErrorKind::Http { status: 404 }, "http 404").into()) }
            })
            .await;
        assert_eq!(client_error_status(res.unwrap_err().as_ref()), Some(404));
        assert_eq!(calls.get(), 1 + MAX_SEGMENT_REFUSALS);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_ends_the_wait() {
        let res: Result<(), _> =
            ride_out_outage(TOTAL, &Notify::new(), &AtomicBool::new(true), "init", || async {
                panic!("asked although stopped")
            })
            .await;
        assert!(res.is_err());
    }
}

use super::{plan_buffer, segments_for_target, typical_segment_secs, BufferConfig};

#[test]
fn base_url_is_the_manifest_directory() {
    type P = super::Player<crate::test_support::NullVideoSink, crate::test_support::TestSink>;
    let base = |u: &str| P::parse_base_url(u).unwrap();
    assert_eq!(base("http://h:8765/a/b/m.mpd"), "http://h:8765/a/b/");
    assert_eq!(base("http://h:8765/m.mpd"), "http://h:8765/");
    assert_eq!(base("https://cdn/x/m.mpd?token=1#t"), "https://cdn/x/");
}

#[test]
fn buffer_plan_follows_time_bytes_and_refill() {
    let cfg = BufferConfig::default(); // 30 s, continuous, 96 MiB
    // 6 s segments at 3 Mb/s: time-bound (5 segments), continuous.
    let p = plan_buffer(&cfg, 6.0, 3_000_000);
    assert_eq!((p.capacity, p.refill_below), (5, usize::MAX));
    // 4K at 40 Mb/s: 30 MB per segment, so the 96 MiB cap wins (3).
    assert_eq!(plan_buffer(&cfg, 6.0, 40_000_000).capacity, 3);
    // Hysteresis: refill below 12 s = 2 segments.
    let burst = BufferConfig { min_secs: 12, ..cfg };
    assert_eq!(plan_buffer(&burst, 6.0, 3_000_000).refill_below, 2);
    // Never below 2 segments, even with a tiny byte cap.
    let tiny = BufferConfig { max_bytes: 1, ..cfg };
    assert_eq!(plan_buffer(&tiny, 6.0, 40_000_000).capacity, 2);
}

fn seg(start_s: u64, end_s: u64) -> Segment {
    Segment::new(&"http://x/".to_string(), &"s.m4s".to_string(), 0, 0, Some(start_s * 1000), Some(end_s * 1000), Some(1000)).unwrap()
}

#[test]
fn buffer_target_is_the_tighter_of_time_and_bytes() {
    let cfg = BufferConfig { max_secs: 30, max_bytes: 64 * 1024 * 1024, ..BufferConfig::default() };
    // 8 Mbps: 64 MiB is ~67 s, the 30 s target is tighter.
    assert_eq!(buffer_target_ms(&cfg, 8_000_000), 30_000);
    // 40 Mbps (4K): 64 MiB is ~13.4 s.
    assert_eq!(buffer_target_ms(&cfg, 40_000_000), 13_421);
    // Unknown bitrate: the time target; a tiny byte cap: never under 2 s.
    assert_eq!(buffer_target_ms(&cfg, 0), 30_000);
    let tiny = BufferConfig { max_bytes: 1024, ..cfg };
    assert_eq!(buffer_target_ms(&tiny, 40_000_000), 2_000);
}

#[test]
fn buffer_capacity_follows_the_real_segment_duration() {
    // 6 s segments, short last one: the median ignores it.
    let six: Vec<Segment> = (0..5).map(|i| seg(i * 6, i * 6 + 6)).chain([seg(30, 31)]).collect();
    assert_eq!(typical_segment_secs(&six), Some(6.0));
    assert_eq!(segments_for_target(8, 6.0), 2);
    assert_eq!(segments_for_target(30, 6.0), 5);
    // 2 s segments keep the old 8 s -> 4 segments.
    assert_eq!(segments_for_target(8, 2.0), 4);
    // Never below 2, and untimed segments fall back to the estimate.
    assert_eq!(segments_for_target(1, 10.0), 2);
    assert_eq!(typical_segment_secs(&[seg(0, 0)]), None);
}

use super::*;
use crate::crypto::SencEntry;
use crate::tracks::segment::Segment;
use crate::parsers::sidecar::{self, SubtitleFormat};

const SRT: &str = "1
00:00:01,000 --> 00:00:04,000
První řádek

2
00:00:05,000 --> 00:00:07,000
Druhý
";

fn parsed(src: &str) -> sidecar::ParsedSidecar {
    sidecar::parse(src.as_bytes(), SubtitleFormat::Auto, None, 0).unwrap()
}

#[test]
fn external_track_carries_its_cues_and_needs_no_network() {
    let (rep, adaptation) = external_track(
        EXTERNAL_TEXT_ID_BASE,
        parsed(SRT),
        &ExternalSubtitleOptions {
            language: Some("cs".to_string()),
            ..Default::default()
        },
    );

    // The whole point: selecting this must not hit the network, so
    // every URL-ish field has to be empty and the cues present.
    assert!(rep.is_external());
    assert!(rep.single_file_url.is_none());
    assert!(rep.segment_init.is_none());
    assert!(rep.segments.is_empty());
    assert_eq!(rep.external_cues.as_ref().unwrap().len(), 2);

    // ...and it has to survive the gate text_play applies to
    // manifest tracks, or it would be skipped as undecodable.
    assert!(rep.is_webvtt());

    assert_eq!(adaptation.language(), Some("cs"));
    assert_eq!(adaptation.role(), Some("subtitle"));
    assert!(!adaptation.is_forced());
    assert_eq!(adaptation.representations.len(), 1);
}

#[test]
fn external_track_label_reports_cue_count_not_bitrate() {
    let (rep, _) = external_track(1, parsed(SRT), &ExternalSubtitleOptions::default());
    // bandwidth is 0 for a local file; quoting "0 kbps" would be noise.
    assert_eq!(rep.label(), "WebVTT · 2 cues");
}

#[test]
fn external_track_can_be_marked_forced() {
    let (_, adaptation) = external_track(
        1,
        parsed(SRT),
        &ExternalSubtitleOptions {
            forced: true,
            ..Default::default()
        },
    );
    assert!(adaptation.is_forced());
}

#[test]
fn subrip_and_webvtt_get_distinct_mime_types() {
    let (srt, _) = external_track(1, parsed(SRT), &ExternalSubtitleOptions::default());
    assert_eq!(srt.mime_type, "application/x-subrip");

    let vtt_src = "WEBVTT

00:00:01.000 --> 00:00:02.000
hi
";
    let (vtt, _) = external_track(2, parsed(vtt_src), &ExternalSubtitleOptions::default());
    assert_eq!(vtt.mime_type, "text/vtt");
    // Both normalise to wvtt: downstream only ever sees parsed cues.
    assert_eq!(srt.codecs, "wvtt");
    assert_eq!(vtt.codecs, "wvtt");
}


/// Build a segment whose `start_time` / `end_time` work out to the
/// passed-in milliseconds — handy because `find_segment_index` only
/// reads `end_time`. Uses timescale=1000 so the base values ARE the
/// ms values directly.
fn seg_ms(start_ms: u64, end_ms: u64) -> Segment {
    Segment::new(
        &String::new(),
        &String::new(),
        0,
        0,
        Some(start_ms),
        Some(end_ms),
        Some(1000),
    )
    .expect("stub segment")
}

// ---------------- find_segment_index ----------------

#[test]
fn find_segment_index_empty_returns_zero() {
    // Empty slice — the function returns 0 as a "no-op safe" sentinel.
    // Callers gate their use of the result on the segments being
    // non-empty in practice, but the function itself shouldn't panic.
    assert_eq!(find_segment_index(&[], Duration::from_secs(5)), 0);
}

#[test]
fn find_segment_index_picks_segment_containing_target() {
    let segs = vec![
        seg_ms(0, 5000),
        seg_ms(5000, 10000),
        seg_ms(10000, 15000),
    ];
    // 0 ms → segment 0 (end_time 5000 > 0)
    assert_eq!(find_segment_index(&segs, Duration::ZERO), 0);
    // 4999 ms → segment 0 (still inside)
    assert_eq!(find_segment_index(&segs, Duration::from_millis(4999)), 0);
    // 5000 ms → boundary; end_time>target so segment 1 (the one
    // starting at 5000), not segment 0 (whose end_time IS 5000 — fails
    // the strict `>` check).
    assert_eq!(find_segment_index(&segs, Duration::from_millis(5000)), 1);
    // 7500 ms → segment 1
    assert_eq!(find_segment_index(&segs, Duration::from_millis(7500)), 1);
    // 12500 ms → segment 2
    assert_eq!(find_segment_index(&segs, Duration::from_millis(12500)), 2);
}

#[test]
fn find_segment_index_target_past_end_returns_last() {
    let segs = vec![seg_ms(0, 5000), seg_ms(5000, 10000)];
    // Target way past the last segment's end_time — falls through
    // the loop, returns segments.len()-1 so the caller can still
    // index into the slice without bounds checks.
    assert_eq!(find_segment_index(&segs, Duration::from_secs(3600)), 1);
}

#[test]
fn find_segment_index_single_segment() {
    let segs = vec![seg_ms(0, 5000)];
    assert_eq!(find_segment_index(&segs, Duration::ZERO), 0);
    assert_eq!(find_segment_index(&segs, Duration::from_millis(2500)), 0);
    // Past end → still returns 0 (the last/only index).
    assert_eq!(find_segment_index(&segs, Duration::from_secs(100)), 0);
}

#[test]
fn find_segment_index_real_dash_timings() {
    // 6-second segments (real-world DASH cadence — matches the
    // user's manifest where segment 0 spans pts 83..5964ms).
    let segs: Vec<Segment> = (0..10)
        .map(|i| seg_ms(i * 6000, (i + 1) * 6000))
        .collect();

    // Playback at 14.5 s → segment 2 (12-18 s window).
    assert_eq!(find_segment_index(&segs, Duration::from_millis(14_500)), 2);
    // Right after a segment boundary (24.001 s) → segment 4.
    assert_eq!(find_segment_index(&segs, Duration::from_millis(24_001)), 4);
}

// ---- buffer-ahead gauge across an ABR swap ------------------------------

/// A prefetch with nothing behind it but the fields the gauge handover
/// touches; the download half is a closed channel and a finished task.
fn swap_prefetch(dl_pts_ms: i64) -> VideoPrefetch {
    let (_tx, rx) = mpsc::channel::<DataSegment>(1);
    VideoPrefetch {
        width: 1920,
        height: 1080,
        init_data: Vec::new(),
        hvcc_nalus: Vec::new(),
        decoder_config_record: Vec::new(),
        color: Default::default(),
        dovi_profile: None,
        track_crypto: None,
        download_rx: rx,
        download_handle: crate::rt::spawn(async { Ok(()) }),
        primed: Arc::new(Notify::new()),
        first_prepared: None,
        dl_pts_ms: Arc::new(std::sync::atomic::AtomicI64::new(dl_pts_ms)),
        // A swap prefetch starts out NOT publishing the shared gauge.
        track_dl: Arc::new(AtomicBool::new(false)),
        feed_end: Arc::new(AtomicUsize::new(usize::MAX)),
    }
}

#[tokio::test]
async fn the_buffer_gauge_follows_the_rung_that_will_actually_play() {
    let stats = Arc::new(StatsState::default());
    // OLD had fetched 40 s ahead in a representation about to be dropped.
    stats.last_decoded_pts_ms.store(40_000, Ordering::Relaxed);

    let pf = swap_prefetch(12_000);
    assert!(
        !pf.track_dl.load(Ordering::Relaxed),
        "a swap prefetch must not publish the gauge while OLD is still playing"
    );

    pf.take_over_buffer_gauge(&stats);

    assert_eq!(
        stats.last_decoded_pts_ms.load(Ordering::Relaxed),
        12_000,
        "the gauge must drop to what the NEW rung has, not keep OLD's reach"
    );
    assert!(
        pf.track_dl.load(Ordering::Relaxed),
        "NEW must keep the buffer gauge moving: with it false, buffered_ahead_secs froze after the first ABR switch and the up-switch buffer gate kept quality down"
    );
}
// ---- parallel CENC decrypt ----------------------------------------------
//
// The parallel path hands each worker a disjoint `&mut [u8]` carved out of
// the segment with split_at_mut, so a mistake in the arithmetic would not
// be a compile error - it would be silently mis-decrypted video. These
// tests pin it to the serial result, byte for byte.

fn crypto_fixture() -> (TrackCrypto, [u8; 16]) {
    let kid = [0x11u8; 16];
    let key = [0x42u8; 16];
    let mut keys = std::collections::HashMap::new();
    keys.insert(kid, key);
    let tc = TrackCrypto {
        decryptor: Arc::new(crate::crypto::ClearKeyDecryptor::new(keys)),
        kid,
        iv_size: 16,
    };
    (tc, kid)
}

/// Samples of deliberately uneven size, laid out back to back after a
/// header gap, the way a real fragment carries them.
fn sample_layout(sizes: &[usize], header: usize) -> (Vec<(usize, usize)>, Vec<SencEntry>) {
    let mut ranges = Vec::new();
    let mut entries = Vec::new();
    let mut at = header;
    for (i, &sz) in sizes.iter().enumerate() {
        ranges.push((at, sz));
        let mut iv = [0u8; 16];
        iv[15] = (i as u8) + 1; // never all-zero: that means "clear"
        entries.push(SencEntry {
            iv,
            subsamples: Vec::new(),
        });
        at += sz;
    }
    (ranges, entries)
}

fn serial_reference(
    buf: &mut [u8],
    tc: &TrackCrypto,
    ranges: &[(usize, usize)],
    entries: &[SencEntry],
) {
    for ((offset, size), entry) in ranges.iter().zip(entries.iter()) {
        decrypt_one_sample(tc, entry, &mut buf[*offset..offset + size]).unwrap();
    }
}

#[test]
fn parallel_decrypt_matches_the_serial_result() {
    let (tc, _kid) = crypto_fixture();
    // Uneven sizes, like an IDR followed by B-frames.
    let sizes = [900_000usize, 40_000, 30_000, 700_000, 25_000, 500_000, 15_000];
    let header = 2_048;
    let (ranges, entries) = sample_layout(&sizes, header);
    let total = header + sizes.iter().sum::<usize>() + 64; // trailing slack

    let mut original = vec![0u8; total];
    for (i, b) in original.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }

    let mut expected = original.clone();
    serial_reference(&mut expected, &tc, &ranges, &entries);

    for workers in [2usize, 3, 4] {
        let mut got = original.clone();
        decrypt_samples_parallel(&mut got, &tc, &ranges, &entries, workers)
            .unwrap_or_else(|e| panic!("{workers} workers refused the split: {e}"));
        assert_eq!(got, expected, "parallel result differs with {workers} workers");
    }
}

#[test]
fn parallel_decrypt_leaves_bytes_outside_samples_untouched() {
    let (tc, _kid) = crypto_fixture();
    let sizes = [600_000usize, 600_000, 600_000, 600_000];
    let header = 4_096;
    let (ranges, entries) = sample_layout(&sizes, header);
    let total = header + sizes.iter().sum::<usize>() + 1_024;

    let mut buf = vec![0xABu8; total];
    decrypt_samples_parallel(&mut buf, &tc, &ranges, &entries, 4).unwrap();

    assert!(
        buf[..header].iter().all(|&b| b == 0xAB),
        "the header was decrypted over"
    );
    let tail = header + sizes.iter().sum::<usize>();
    assert!(
        buf[tail..].iter().all(|&b| b == 0xAB),
        "the trailing bytes were decrypted over"
    );
}

#[test]
fn parallel_decrypt_refuses_a_layout_it_cannot_split() {
    let (tc, _kid) = crypto_fixture();
    // Overlapping samples: the split would hand two workers the same bytes.
    let ranges = vec![(0usize, 1_000usize), (500, 1_000), (2_000, 1_000)];
    let entries: Vec<SencEntry> = (0..3)
        .map(|i| {
            let mut iv = [0u8; 16];
            iv[15] = i + 1;
            SencEntry {
                iv,
                subsamples: Vec::new(),
            }
        })
        .collect();
    let mut buf = vec![0u8; 4_000];
    assert!(
        decrypt_samples_parallel(&mut buf, &tc, &ranges, &entries, 2).is_err(),
        "an overlapping layout must be refused, not silently mis-decrypted"
    );
}

#[test]
fn a_clear_sample_inside_an_encrypted_segment_is_left_alone() {
    let (tc, _kid) = crypto_fixture();
    let mut entry = SencEntry {
        iv: [0u8; 16], // all-zero IV = the sample is in the clear
        subsamples: Vec::new(),
    };
    let mut buf = vec![7u8; 1_024];
    decrypt_one_sample(&tc, &entry, &mut buf).unwrap();
    assert!(buf.iter().all(|&b| b == 7), "a clear sample was decrypted");

    // Subsamples that encrypt nothing mean the same thing.
    entry.iv = [9u8; 16];
    entry.subsamples = vec![(1_024, 0)];
    let mut buf2 = vec![7u8; 1_024];
    decrypt_one_sample(&tc, &entry, &mut buf2).unwrap();
    assert!(buf2.iter().all(|&b| b == 7), "a zero-encrypted sample was decrypted");
}

// ---- a reused Player starts the next stream from zero ----

use crate::test_support::{NullVideoSink, TestSink};

type TestPlayer = Player<NullVideoSink, TestSink>;

fn test_player() -> TestPlayer {
    Player::with_sinks(Arc::new(NullVideoSink), Arc::new(TestSink::new(0)))
}

/// `open_url` through the prefetch slot: the manifest comes from memory,
/// no network involved.
async fn open_offline(player: &mut TestPlayer, url: &str) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mpd = r#"<MPD mediaPresentationDuration="PT600S"><Period id="0">
<AdaptationSet id="1" contentType="audio" lang="cs">
<Representation id="1" bandwidth="128000" codecs="mp4a.40.2" mimeType="audio/mp4"><BaseURL>a.mp4</BaseURL></Representation>
</AdaptationSet>
</Period></MPD>"#;
    tx.send(Ok(mpd.to_string())).unwrap();
    *player.manifest_prefetch.lock().unwrap() = Some((url.to_string(), rx));
    player.open_url(url).await.expect("open_url");
}

fn audio_track() -> (AudioAdaptation, AudioRepresentation) {
    let base = "http://x/".to_string();
    let file = "a.mp4".to_string();
    let rep = AudioRepresentation {
        id: 1,
        base_url: base.clone(),
        file_url: file.clone(),
        segment_init: Segment::new(&base, &file, 0, 0, None, None, None).unwrap(),
        segment_range: Segment::new(&base, &file, 0, 0, None, None, None).unwrap(),
        segments: vec![seg(0, 6)],
        bandwidth: 128_000,
        codecs: "mp4a.40.2".to_string(),
        mime_type: "audio/mp4".to_string(),
        audio_sampling_rate: 48_000,
        channels: Some(2),
        atmos: false,
    };
    let adaptation = AudioAdaptation {
        id: 1,
        lang: "cs".to_string(),
        subsegment_alignment: true,
        roles: vec![],
        representations: vec![rep.clone()],
    };
    (adaptation, rep)
}

/// What the previous stream leaves behind on a Player: it got past its
/// first frame, played to 20:00, a seek was still pending and an
/// exhausted-retries stop parked a resume position.
async fn leave_previous_stream(player: &TestPlayer) {
    let (a, r) = audio_track();
    player.set_audio_track(&a, &r);
    player.pipeline_live.store(true, Ordering::Relaxed);
    player.position_ms.store(1_200_000, Ordering::Relaxed);
    *player.seek_target.write().await = Some(Duration::from_secs(1_300));
    player.set_start_position(Some(Duration::from_secs(1_250)));
    player.stop().await;
}

fn ass_track(url: &str) -> crate::tracks::text::TextRepresentation {
    crate::tracks::text::TextRepresentation {
        id: 7,
        codecs: "ass".to_string(),
        mime_type: "text/x-ssa".to_string(),
        bandwidth: 1000,
        base_url: String::new(),
        file_url: url.to_string(),
        segment_init: None,
        segment_range: None,
        segments: Vec::new(),
        single_file_url: Some(url.to_string()),
        external_cues: None,
        fonts: Vec::new(),
    }
}

/// A local server that answers every request 404 at once.
async fn not_found_server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        }
    });
    format!("http://{addr}/script.ass")
}

async fn wait_unpaused(player: &TestPlayer) -> bool {
    for _ in 0..100 {
        if !player.is_paused() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// The first `Error` event within a few seconds.
async fn first_error(events: &mut broadcast::Receiver<PlayerEvent>) -> Option<(PlayerErrorKind, String)> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while let Ok(Ok(ev)) = tokio::time::timeout_at(deadline, events.recv()).await {
        if let PlayerEvent::Error { kind, detail } = ev {
            return Some((kind, detail));
        }
    }
    None
}

#[tokio::test]
async fn a_manifest_the_server_refuses_is_reported_as_the_refusal() {
    let mut player = test_player();
    let mut events = player.events();
    let url = not_found_server().await.replace("script.ass", "manifest.mpd");
    assert!(player.open_url(&url).await.is_err());
    let (kind, _) = first_error(&mut events).await.expect("an error event");
    assert_eq!(kind, PlayerErrorKind::Http { status: 404 }, "not manifest_parse");
}

#[tokio::test]
async fn an_unparsable_manifest_is_manifest_parse() {
    let mut player = test_player();
    let mut events = player.events();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tx.send(Ok("<html>not an MPD</html>".to_string())).unwrap();
    *player.manifest_prefetch.lock().unwrap() = Some(("http://x/m.mpd".to_string(), rx));
    assert!(player.open_url("http://x/m.mpd").await.is_err());
    let (kind, _) = first_error(&mut events).await.expect("an error event");
    assert_eq!(kind, PlayerErrorKind::ManifestParse);
}

#[tokio::test]
async fn a_link_the_host_cannot_resolve_is_reported_as_such_and_never_sent() {
    /// Resolves nothing but the manifest, like a host whose link
    /// service is down.
    struct NoLinks;
    #[async_trait::async_trait]
    impl RequestInterceptor for NoLinks {
        async fn intercept(&self, url: String, kind: RequestKind) -> Result<crate::net::PreparedRequest, crate::net::BoxError> {
            match kind {
                RequestKind::Manifest => Ok(crate::net::PreparedRequest { url, ..Default::default() }),
                _ => Err(Box::new(crate::net::LinkUnavailable("link service answered 503".into()))),
            }
        }
    }
    let mut player = test_player();
    player.set_request_interceptor(Arc::new(NoLinks));
    let mut events = player.events();
    // Sent anyway, the index request would come back 404 from here.
    let base = not_found_server().await.replace("script.ass", "");
    let mpd = r#"<MPD mediaPresentationDuration="PT600S"><Period id="0">
<AdaptationSet id="1" contentType="audio" lang="cs">
<Representation id="1" bandwidth="128000" codecs="mp4a.40.2" mimeType="audio/mp4" audioSamplingRate="48000"><BaseURL>a.mp4</BaseURL><SegmentBase indexRange="100-199"><Initialization range="0-99"/></SegmentBase></Representation>
</AdaptationSet>
</Period></MPD>"#;
    let (tx, rx) = tokio::sync::oneshot::channel();
    tx.send(Ok(mpd.to_string())).unwrap();
    let url = format!("{base}m.mpd");
    *player.manifest_prefetch.lock().unwrap() = Some((url.clone(), rx));
    player.open_url(&url).await.expect("the manifest itself is fine");
    assert!(player.prepare().await.is_err());
    let (kind, detail) = first_error(&mut events).await.expect("an error event");
    assert_eq!(kind, PlayerErrorKind::LinkUnavailable, "{detail}");
    assert!(detail.contains("link service answered 503"), "the host's reason reaches the host: {detail}");
}

#[tokio::test]
async fn a_styled_subtitle_track_holds_playback_while_it_downloads() {
    let player = test_player();
    let mut events = player.events();
    // the download fails at once, which ends the hold
    let url = not_found_server().await;
    player.set_subtitle_track(&ass_track(&url));
    assert!(player.is_paused(), "held while the script downloads");
    let mut buffering = false;
    while let Ok(e) = events.try_recv() {
        buffering |= matches!(e, PlayerEvent::Buffering { reason: BufferingReason::TrackSwitch });
    }
    assert!(buffering, "the host is told it is buffering");
    assert!(wait_unpaused(&player).await, "released once the download is over");
    let mut failed = None;
    while let Ok(e) = events.try_recv() {
        if let PlayerEvent::SubtitleTrackFailed { kind, .. } = e {
            failed = Some(kind);
        }
    }
    assert_eq!(failed, Some(PlayerErrorKind::Http { status: 404 }), "the host is told the track failed");

    // A host pause during the hold stays.
    player.set_subtitle_track(&ass_track(&url));
    player.pause();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(player.is_paused(), "the host's pause outlives the hold");

    // Already paused by the host: nothing to hold, nothing resumed.
    player.set_subtitle_track(&ass_track(&url));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(player.is_paused());
}

/// A slow audio flush must not push the seek's stop signal past the point
/// where the play loop starts the next generation: it would end that one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_seeks_stop_signal_never_reaches_the_next_generation() {
    let player = test_player();
    player.audio_renderer.flush_ms.store(150, Ordering::Relaxed);
    player.seek(Duration::from_secs(5));
    while !player.stop_flag.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    // What the play loop does once the old generation is gone.
    assert_eq!(player.seek_target.write().await.take(), Some(Duration::from_secs(5)));
    let next_generation = player.stop.notified();
    assert!(
        tokio::time::timeout(Duration::from_millis(400), next_generation).await.is_err(),
        "the old seek stopped the new pipeline"
    );
}

#[tokio::test]
async fn a_failed_switch_gives_the_selection_back() {
    let player = test_player();
    let rep = |id| crate::tracks::tests::rep(id, 1_000, "hvc1", 1920, 1080);
    *player.video_representation.lock().unwrap() = Some(rep(2));
    player.undo_failed_switch(&rep(2), rep(1));
    assert_eq!(player.video_representation.lock().unwrap().as_ref().unwrap().id, 1);
    // Picked meanwhile: the newer choice stays.
    *player.video_representation.lock().unwrap() = Some(rep(3));
    player.undo_failed_switch(&rep(2), rep(1));
    assert_eq!(player.video_representation.lock().unwrap().as_ref().unwrap().id, 3);
}

#[tokio::test]
async fn open_url_forgets_the_previous_streams_progress() {
    let mut player = test_player();
    leave_previous_stream(&player).await;

    open_offline(&mut player, "http://x/b.mpd").await;

    assert_eq!(player.position(), Duration::ZERO, "progress shown before the new stream plays");
    assert!(player.seek_target.read().await.is_none());
    assert!(player.pending_resume.lock().unwrap().is_none(), "old resume position would start the new stream");
    assert!(!player.pipeline_live.load(Ordering::Relaxed));
    assert!(player.audio_representation.lock().unwrap().is_none(), "selection points at the old manifest");
    assert!(player.video_representation.lock().unwrap().is_none());
    assert!(player.subtitle_representation.lock().unwrap().is_none());
}

#[tokio::test]
async fn picking_tracks_on_a_reused_player_does_not_start_at_the_old_position() {
    // The host flow: open â†’ prepare â†’ resume â†’ default track picks â†’
    // play(). Before the reset, the audio pick saw `pipeline_live` from
    // the old stream and parked seek(position()) = 20:00 of the OLD
    // stream, which play() takes ahead of the resume.
    let mut player = test_player();
    leave_previous_stream(&player).await;

    open_offline(&mut player, "http://x/b.mpd").await;
    player.set_start_position(Some(Duration::from_secs(42)));
    let (a, r) = audio_track();
    player.change_audio_track(&a, &r);
    // A rebuild seek, if one were issued, lands from a spawned task.
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert!(player.seek_target.read().await.is_none(), "a seek would shadow the resume position");
    assert_eq!(*player.pending_resume.lock().unwrap(), Some(Duration::from_secs(42)));
}

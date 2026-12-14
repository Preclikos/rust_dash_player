//! The event and track JSON is the contract every host (Kotlin, Swift, JS)
//! parses. It is built by hand, so these tests parse it with a real JSON
//! parser and check the keys the hosts read.

use super::*;
use player::{BufferingReason, PlayerErrorKind, TrackInfo, TrackKind};
use serde_json::Value;
use std::time::Duration;

fn parse(s: &str) -> Value {
    serde_json::from_str(s).unwrap_or_else(|e| panic!("not JSON ({e}): {s}"))
}

fn info(label: &str) -> TrackInfo {
    TrackInfo {
        representation_id: 7,
        codec: "HEVC".into(),
        bitrate_bps: 8_000_000,
        width: Some(1920),
        height: Some(1080),
        fps: None,
        channels: None,
        sample_rate_hz: None,
        language: None,
        label: label.into(),
        hdr10: false,
        dolby_vision: false,
    }
}

fn stats(peak: Option<[f32; 2]>, drift: Option<i64>) -> PlayerEvent {
    PlayerEvent::Stats {
        position_ms: 61_000,
        video_frames_decoded: 1500,
        video_frames_dropped: 3,
        video_late_frames: 1,
        audio_underruns: 0,
        net_stall_ms: 0,
        decoder_name: "d3d11va \"hw\"".into(),
        current_resolution: Some((1920, 1080)),
        audio_peak_db: peak,
        av_drift_ms: drift,
        video_buffer_ahead_ms: 24_000,
        audio_buffer_ahead_ms: 25_000,
        video_segment: 15,
        stall_events: 0,
        pipeline_retries: 0,
        render_gap_max_ms: 45,
        judder_frames: 0,
        interval_hist: [1, 2, 1400, 3],
        bandwidth_bps: 12_000_000,
    }
}

#[test]
fn every_event_is_json_with_its_type() {
    let events = [
        (PlayerEvent::Idle, "idle"),
        (
            PlayerEvent::ManifestLoaded {
                duration: Duration::from_secs(5400),
                video_tracks: 6,
                audio_tracks: 2,
                subtitle_tracks: 3,
            },
            "manifest_loaded",
        ),
        (PlayerEvent::Prepared, "prepared"),
        (PlayerEvent::Buffering { reason: BufferingReason::Seek }, "buffering"),
        (PlayerEvent::Ready { position: Duration::from_millis(1234) }, "ready"),
        (PlayerEvent::Playing, "playing"),
        (PlayerEvent::Paused, "paused"),
        (
            PlayerEvent::Position {
                position: Duration::from_millis(1500),
                duration: Duration::from_secs(60),
                buffered_ahead_secs: 12.3456,
                bandwidth_bps: 9_000_000,
            },
            "position",
        ),
        (PlayerEvent::TrackChanged { kind: TrackKind::Video, info: info("1080p") }, "track_changed"),
        (PlayerEvent::GlitchRecovered { detail: "decoder restarted".into() }, "glitch_recovered"),
        (
            PlayerEvent::SubtitleTrackFailed {
                representation_id: 3,
                kind: PlayerErrorKind::Http { status: 404 },
                detail: "gone".into(),
            },
            "subtitle_track_failed",
        ),
        (stats(Some([-3.25, -120.0]), Some(-12)), "stats"),
        (PlayerEvent::EndOfStream, "end_of_stream"),
        (PlayerEvent::Error { kind: PlayerErrorKind::Decoder, detail: "boom".into() }, "error"),
    ];
    for (ev, ty) in events {
        assert_eq!(parse(&event_to_json(&ev))["type"], ty);
    }
}

#[test]
fn fields_the_hosts_read() {
    let v = parse(&event_to_json(&PlayerEvent::Position {
        position: Duration::from_millis(1500),
        duration: Duration::from_secs(60),
        buffered_ahead_secs: 12.3456,
        bandwidth_bps: 9_000_000,
    }));
    assert_eq!(v["position_ms"], 1500);
    assert_eq!(v["duration_ms"], 60_000);
    assert_eq!(v["buffered_ahead_secs"].as_f64(), Some(12.346));
    assert_eq!(v["bandwidth_bps"], 9_000_000);

    let v = parse(&event_to_json(&stats(Some([-3.25, -120.0]), Some(-12))));
    assert_eq!(v["decoder"], "d3d11va \"hw\"");
    assert_eq!((v["width"].as_u64(), v["height"].as_u64()), (Some(1920), Some(1080)));
    assert_eq!(v["av_drift_ms"], -12);
    assert_eq!(v["int_42_58"], 1400);
    assert_eq!(v["audio_peak_db"][1].as_f64(), Some(-120.0));

    let v = parse(&event_to_json(&PlayerEvent::TrackChanged { kind: TrackKind::Audio, info: info("Czech · 5.1") }));
    assert_eq!(v["kind"], "audio");
    assert_eq!(v["representation_id"], 7);
    assert_eq!(v["label"], "Czech · 5.1");
}

#[test]
fn unmeasured_values_are_null_not_zero() {
    let v = parse(&event_to_json(&stats(None, None)));
    assert!(v["av_drift_ms"].is_null());
    assert!(v["audio_peak_db"].is_null());
}

#[test]
fn non_finite_numbers_stay_valid_json() {
    // A NaN sample makes the peak meter NaN; `format!` would print `NaN`.
    let v = parse(&event_to_json(&stats(Some([f32::NAN, f32::NEG_INFINITY]), Some(0))));
    assert!(v["audio_peak_db"][0].is_null() && v["audio_peak_db"][1].is_null());
    let v = parse(&event_to_json(&PlayerEvent::Position {
        position: Duration::ZERO,
        duration: Duration::ZERO,
        buffered_ahead_secs: f32::INFINITY,
        bandwidth_bps: 0,
    }));
    assert!(v["buffered_ahead_secs"].is_null());
}

#[test]
fn strings_survive_escaping() {
    let nasty = "quote \" backslash \\ newline \n tab \t bell \u{7} cr \r emoji 🎬 czech ěščř";
    let v = parse(&event_to_json(&PlayerEvent::GlitchRecovered { detail: nasty.into() }));
    assert_eq!(v["detail"], nasty);
}

#[test]
fn error_kinds_are_the_documented_strings() {
    let kinds = [
        (PlayerErrorKind::Network, "network"),
        (PlayerErrorKind::Http { status: 403 }, "http_403"),
        (PlayerErrorKind::Interceptor, "interceptor"),
        (PlayerErrorKind::LinkUnavailable, "link_unavailable"),
        (PlayerErrorKind::LicenseResolver, "license_resolver"),
        (PlayerErrorKind::ManifestParse, "manifest_parse"),
        (PlayerErrorKind::Decoder, "decoder"),
        (PlayerErrorKind::AudioOutput, "audio_output"),
        (PlayerErrorKind::UnsupportedGpu, "gpu_unsupported"),
        (PlayerErrorKind::Other, "other"),
    ];
    for (kind, want) in kinds {
        let v = parse(&event_to_json(&PlayerEvent::Error { kind, detail: "d".into() }));
        assert_eq!(v["kind"], want);
        assert_eq!(v["detail"], "d");
        // The pre-player fatal path emits the same shape.
        assert_eq!(parse(&fatal_error_json(kind, "d")), v);
    }
}

#[test]
fn buffering_reasons_and_track_kinds() {
    for (reason, want) in [
        (BufferingReason::Initial, "initial"),
        (BufferingReason::Stall, "stall"),
        (BufferingReason::Seek, "seek"),
        (BufferingReason::TrackSwitch, "track_switch"),
    ] {
        assert_eq!(parse(&event_to_json(&PlayerEvent::Buffering { reason }))["reason"], want);
    }
    for (kind, want) in [(TrackKind::Video, "video"), (TrackKind::Audio, "audio"), (TrackKind::Subtitle, "subtitle")] {
        assert_eq!(parse(&event_to_json(&PlayerEvent::TrackChanged { kind, info: info("x") }))["kind"], want);
    }
}

#[test]
fn an_empty_track_list_is_json() {
    let t = Tracks { duration: Duration::from_millis(90_500), video: Vec::new(), audio: Vec::new(), text: Vec::new() };
    let v = parse(&tracks_to_json(&t));
    assert_eq!(v["durationMs"], 90_500);
    assert_eq!(v["video"], Value::Array(Vec::new()));
    assert_eq!(v["audio"], Value::Array(Vec::new()));
    assert_eq!(v["text"], Value::Array(Vec::new()));
}

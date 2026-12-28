//! Test doubles shared by unit tests in more than one module.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::renderers::AudioSink;

/// Audio sink whose reported position is whatever the test puts in it.
///
/// The clock and the audio-output watchdog both hinge on what this position
/// does — advancing, standing still, or absent — so both drive it from here.
pub(crate) struct TestSink {
    pub(crate) played_ms: AtomicU64,
    /// False makes `played_since_flush_ms` report "no clock at all".
    pub(crate) has_clock: AtomicBool,
    /// How long `flush` blocks, ms (a passthrough AudioTrack call can).
    pub(crate) flush_ms: AtomicU64,
}

impl TestSink {
    pub(crate) fn new(played_ms: u64) -> Self {
        Self {
            played_ms: AtomicU64::new(played_ms),
            has_clock: AtomicBool::new(true),
            flush_ms: AtomicU64::new(0),
        }
    }
}

impl AudioSink for TestSink {
    fn put_samples<'a>(
        &'a self,
        _samples: &'a [f32],
    ) -> impl std::future::Future<Output = ()> + Send + 'a {
        async {}
    }
    fn sample_rate(&self) -> u32 {
        48_000
    }
    fn played_since_flush_ms(&self) -> Option<u64> {
        self.has_clock
            .load(Ordering::Relaxed)
            .then(|| self.played_ms.load(Ordering::Relaxed))
    }
    fn flush(&self) {
        let ms = self.flush_ms.load(Ordering::Relaxed);
        if ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
    }
    fn stop(&self) -> impl std::future::Future<Output = ()> + Send + '_ {
        async {}
    }
    fn set_volume(&self, _volume: f32) {}
    fn get_volume(&self) -> f32 {
        1.0
    }
    fn set_paused(&self, _paused: bool) {}
}

/// Video sink that drops every frame: enough to build a `Player` in a test
/// that exercises its state handling, not presentation.
pub(crate) struct NullVideoSink;

impl crate::renderers::VideoSink for NullVideoSink {
    fn render_frame(
        &self,
        _frame: crate::decoders::DecodedVideoFrame,
    ) -> impl std::future::Future<Output = ()> + Send + '_ {
        async {}
    }
    fn resize(&self, _size: crate::PhysicalSize<u32>) -> impl std::future::Future<Output = ()> + Send + '_ {
        async {}
    }
    fn change_frame_size(
        &self,
        _size: crate::PhysicalSize<u32>,
    ) -> impl std::future::Future<Output = ()> + Send + '_ {
        async {}
    }
}

/// Env var that turns a hardware test's skip into a failure.
pub(crate) const REQUIRE_HW_ENV: &str = "PLAYER_TEST_REQUIRE_HW";

/// A test that needs a GPU or a hardware decoder found none. Locally that is
/// a skip (printed, the test passes); with [`REQUIRE_HW_ENV`] set — a runner
/// known to have the hardware — it fails, so a green run means the hardware
/// path was really exercised.
pub(crate) fn skip_without_hw(what: &str) {
    if std::env::var_os(REQUIRE_HW_ENV).is_some() {
        panic!("{what}, and {REQUIRE_HW_ENV} is set");
    }
    eprintln!("SKIP: {what}");
}

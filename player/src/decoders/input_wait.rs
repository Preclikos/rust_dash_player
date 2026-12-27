//! How long a decoder has been refusing input (MediaCodec direct mode).

use std::time::{Duration, Instant};

/// A gap between two polls longer than this was not spent waiting for the
/// codec: the decode task was elsewhere (blocked on the full frame channel
/// while playback is paused, or not scheduled). The wait starts over.
const POLL_GAP: Duration = Duration::from_millis(250);
const WARN_EVERY_MS: u64 = 1_000;

/// One uninterrupted wait for an input buffer. Dropped by the decoder as soon
/// as input is taken or a frame comes out.
pub(crate) struct InputWait {
    since: Instant,
    last_poll: Instant,
    next_warn_ms: u64,
}

impl InputWait {
    pub(crate) fn new(now: Instant) -> Self {
        Self { since: now, last_poll: now, next_warn_ms: WARN_EVERY_MS }
    }

    /// Another refusal at `now`; returns the wait so far, ms.
    pub(crate) fn poll(&mut self, now: Instant) -> u64 {
        if now.saturating_duration_since(self.last_poll) > POLL_GAP {
            *self = Self::new(now);
        }
        self.last_poll = now;
        now.saturating_duration_since(self.since).as_millis() as u64
    }

    /// True once per second of waiting.
    pub(crate) fn warn_due(&mut self, waited_ms: u64) -> bool {
        if waited_ms < self.next_warn_ms {
            return false;
        }
        self.next_warn_ms = waited_ms + WARN_EVERY_MS;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_codec_that_keeps_refusing_adds_up() {
        let t0 = Instant::now();
        let mut w = InputWait::new(t0);
        let mut waited = 0;
        for i in 1..=1500u64 {
            waited = w.poll(t0 + Duration::from_millis(2 * i));
        }
        assert_eq!(waited, 3_000);
    }

    #[test]
    fn time_spent_elsewhere_does_not_count() {
        let t0 = Instant::now();
        let mut w = InputWait::new(t0);
        assert_eq!(w.poll(t0 + Duration::from_millis(100)), 100);
        // Paused for a minute with the frame channel full.
        assert_eq!(w.poll(t0 + Duration::from_secs(60)), 0);
        assert_eq!(w.poll(t0 + Duration::from_millis(60_002)), 2);
    }

    #[test]
    fn warns_once_a_second() {
        let mut w = InputWait::new(Instant::now());
        assert!(!w.warn_due(998));
        assert!(w.warn_due(1_000));
        assert!(!w.warn_due(1_002));
        assert!(w.warn_due(2_000));
    }
}

//! Adaptive bitrate strategy. See PLAYER_INTEGRATION.md §6.2.
//!
//! Two modes:
//!   - [`AbrStrategy::Manual`] — the player never changes the user's selection.
//!     `set_video_track` / `change_video_track` are sticky.
//!   - [`AbrStrategy::BandwidthEwma`] — a background tick task periodically
//!     reconsiders the chosen representation against `ewma_bps`, picking the
//!     highest representation whose `bitrate * safety_factor` fits the
//!     measured EWMA. Switches fire `TrackChanged` events.
//!
//! ### HDR / bit-depth policy
//!
//! Orthogonal to bandwidth, the auto-pick respects an [`AbrVideoProfile`]
//! that constrains *which* representations are eligible at all. The bitrate
//! selector then picks among the filtered set. The default `Adaptive` is a
//! no-op (every representation eligible); the other variants let the host
//! UI scope ABR to SDR-only, HDR-preferred, or a fixed bit-depth lane.
//! See [`AbrVideoProfile::filter_indices`].
//!
//! ### Manual override
//!
//! When the consumer calls `Player::change_video_track`, the strategy
//! automatically flips back to `Manual`. The intent is: "the user just
//! made an explicit choice, stick with it until they re-enable ABR".
//! Re-arm ABR with another `set_abr_strategy(BandwidthEwma { .. })`.

use std::time::Duration;

use crate::tracks::video::VideoRepresentation;

/// Configures how the player picks among the video representations in the
/// currently selected `VideoAdaptation`.
#[derive(Clone, Copy, Debug, Default)]
pub enum AbrStrategy {
    /// Fixed selection — never auto-switch. The player respects whatever
    /// was passed to `set_video_track` / `change_video_track`.
    #[default]
    Manual,
    /// Bandwidth-based ABR. On each tick, pick the highest representation
    /// whose `bitrate_bps * safety_factor <= ewma_bps`. A safety factor of
    /// `1.25` is a sane default: leaves 25% headroom for transient dips.
    BandwidthEwma { safety_factor: f32 },
}

/// Bit-depth / HDR policy applied to the candidate set *before* the bandwidth
/// selector picks. Lets the host UI restrict the auto-switch to a slice of
/// the available representations without rewriting the manifest query.
///
/// All variants are no-ops on adaptations that don't contain the relevant
/// flavour (e.g. `HdrPreferred` is identical to `Adaptive` for an
/// SDR-only stream).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AbrVideoProfile {
    /// Only 8-bit SDR representations are eligible. HDR10 and Dolby Vision
    /// reps are filtered out even when present in the adaptation set.
    /// Use this when the host has decided the user (or hardware) shouldn't
    /// see HDR — e.g. `PlayerCapabilities::hdr10 == false`, or the user
    /// explicitly toggled HDR off in settings.
    SdrOnly,

    /// HDR10 representations are preferred when the adaptation contains
    /// any. The bitrate selector then picks the highest HDR10 rep that
    /// fits the bandwidth budget; SDR fallback only kicks in when there
    /// are no HDR10 reps in the set.
    HdrPreferred,

    /// Lock to a specific Y'CbCr bit depth (typically 8 or 10). The
    /// selector ignores reps that don't match. Useful when ABR mid-stream
    /// decoder reinit is undesirable — pin the lane and let bitrate alone
    /// drive switches.
    LockedDepth(u8),

    /// No restriction — bitrate is the only criterion. Default. Matches
    /// the pre-AbrVideoProfile behaviour.
    #[default]
    Adaptive,
}

impl AbrVideoProfile {
    /// Return the indices (into `reps`) of representations eligible under
    /// this profile. The bitrate selector should run against the
    /// corresponding bandwidth slice and remap the result back through
    /// these indices.
    ///
    /// Returns an empty `Vec` only when the profile filters out every
    /// representation — caller should keep the currently-playing rep in
    /// that case rather than picking something the policy forbids.
    pub fn filter_indices(&self, reps: &[VideoRepresentation]) -> Vec<usize> {
        let any_hdr = reps.iter().any(|r| r.hdr10 || r.dolby_vision);
        reps.iter()
            .enumerate()
            .filter(|(_, r)| self.allows(r, any_hdr))
            .map(|(i, _)| i)
            .collect()
    }

    fn allows(&self, r: &VideoRepresentation, any_hdr_in_set: bool) -> bool {
        // A Dolby Vision rep without a playable base layer (profile 5
        // IPTPQc2) can never render correctly — no profile may select it.
        if r.dolby_vision && !r.dv_base_layer_playable() {
            return false;
        }
        match self {
            AbrVideoProfile::SdrOnly => !r.hdr10 && !r.dolby_vision,
            AbrVideoProfile::HdrPreferred => {
                if any_hdr_in_set {
                    r.hdr10 || r.dolby_vision
                } else {
                    // The adaptation has no HDR reps at all — fall through
                    // to "everything eligible" so we don't strand the user
                    // on no representation.
                    true
                }
            }
            AbrVideoProfile::LockedDepth(8) => !r.is_10bit(),
            AbrVideoProfile::LockedDepth(10) => r.is_10bit(),
            // Unknown bit depth requested — be permissive rather than
            // strand the user.
            AbrVideoProfile::LockedDepth(_) => true,
            AbrVideoProfile::Adaptive => true,
        }
    }
}

/// hls.js `abrBandWidthFactor` (0.95): the rung being played is KEPT while
/// its bitrate still fits this fraction of the estimate. Switching down
/// therefore needs the estimate to fall below the rung itself, while
/// switching up needs `bitrate × safety_factor ≤ estimate` — two different
/// thresholds, which is what stops an estimate hovering at a rung boundary
/// from flapping every switch interval. (Measured on the Streamer: 4K ↔
/// 1440p every ~10 s with the estimate swinging 15.9–19.5 Mbps around
/// 14 Mbps × 1.25; with this rule the same trace stays put.)
pub const ABR_STAY_FACTOR: f64 = 0.95;

/// Given the available representations (in any order), the current EWMA in
/// bits per second and the index of the rung being played (`None` at start),
/// return the index of the representation the ABR engine wants to play, or
/// `None` on an empty list.
///
/// Up: the highest `bandwidth` with `bandwidth * safety_factor <= ewma_bps`
/// (`safety_factor` 1.43 ≈ hls.js `abrBandWidthUpFactor` / ExoPlayer
/// `bandwidthFraction` 0.7). Down: only when the current rung no longer fits
/// `ewma_bps × ABR_STAY_FACTOR`, and then to the highest rung that does fit
/// the up-budget. If nothing fits at all, the lowest-bitrate rung — better
/// to render something than nothing.
pub fn pick_representation(
    bandwidths_bps: &[u64],
    ewma_bps: u64,
    safety_factor: f32,
    current: Option<usize>,
) -> Option<usize> {
    if bandwidths_bps.is_empty() {
        return None;
    }
    let budget = (ewma_bps as f64 / safety_factor.max(0.1) as f64) as u64;
    let mut best: Option<(usize, u64)> = None;
    let mut min: Option<(usize, u64)> = None;
    for (i, &bw) in bandwidths_bps.iter().enumerate() {
        if bw <= budget {
            match best {
                Some((_, cur)) if cur >= bw => {}
                _ => best = Some((i, bw)),
            }
        }
        match min {
            Some((_, cur)) if cur <= bw => {}
            _ => min = Some((i, bw)),
        }
    }
    let pick = best.map(|(i, _)| i).or(min.map(|(i, _)| i))?;
    // Hysteresis: a down-switch is only taken once the current rung has
    // genuinely stopped fitting the estimate.
    if let Some(cur) = current.filter(|&c| c < bandwidths_bps.len()) {
        let cur_bw = bandwidths_bps[cur];
        if bandwidths_bps[pick] < cur_bw && (cur_bw as f64) <= ewma_bps as f64 * ABR_STAY_FACTOR {
            return Some(cur);
        }
    }
    Some(pick)
}

// ---------------------------------------------------------------------------
// Throughput estimate
// ---------------------------------------------------------------------------

/// Exponentially weighted moving average weighted by time, not by sample
/// count (Shaka Player `ewma.js`): a sample's weight is how long its download
/// took, so a segment that crawled for 6 s outweighs one that took 0.2 s.
#[derive(Clone, Copy, Debug)]
struct Ewma {
    alpha: f64,
    estimate: f64,
    total_weight: f64,
}

impl Ewma {
    fn with_half_life(secs: f64) -> Self {
        Self { alpha: (0.5f64.ln() / secs).exp(), estimate: 0.0, total_weight: 0.0 }
    }

    fn sample(&mut self, weight: f64, value: f64) {
        let a = self.alpha.powf(weight);
        let next = value * (1.0 - a) + a * self.estimate;
        if next.is_finite() {
            self.estimate = next;
            self.total_weight += weight;
        }
    }

    /// Zero-factor corrected: the average starts at 0, which would bias the
    /// first estimates low.
    fn get(&self) -> f64 {
        let zero_factor = 1.0 - self.alpha.powf(self.total_weight);
        if zero_factor <= 0.0 {
            0.0
        } else {
            self.estimate / zero_factor
        }
    }
}

/// Segment-download throughput estimate the ABR decides on (Shaka Player's
/// `EwmaBandwidthEstimator`): a fast (2 s half-life) and a slow (5 s)
/// time-weighted average, and the estimate is the LOWER of the two. A drop
/// reaches the estimate within a segment or two through the fast average; a
/// rise has to last long enough to lift the slow one as well. That asymmetry
/// is what keeps a fluctuating link from walking the ladder up on every
/// short good spell.
///
/// Fed by VIDEO segments only. An audio segment (~130 KiB) is over in one
/// round trip, so its rate measures latency, not the link, and it downloads
/// side by side with video, so each of the two saw only part of the link.
/// The old per-sample average gave such a sample the same weight as a 10 MB
/// video segment, and the estimate swung with whichever track happened to
/// finish last.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BandwidthEstimator {
    fast: Ewma,
    slow: Ewma,
}

impl Default for BandwidthEstimator {
    fn default() -> Self {
        Self { fast: Ewma::with_half_life(2.0), slow: Ewma::with_half_life(5.0) }
    }
}

impl BandwidthEstimator {
    /// Shaka `minBytes`: below this a download is a round trip, not a rate.
    pub(crate) const MIN_SAMPLE_BYTES: usize = 16_000;

    /// One finished download. Returns the new estimate in bits per second,
    /// or `None` when the sample was too small to count.
    pub(crate) fn sample(&mut self, bytes: usize, elapsed: std::time::Duration) -> Option<u64> {
        let secs = elapsed.as_secs_f64();
        if bytes < Self::MIN_SAMPLE_BYTES || secs <= 0.0 {
            return None;
        }
        // A download that "took" under a millisecond is a cache hit or a
        // clock artefact; clamp so it cannot claim terabits.
        let secs = secs.max(0.001);
        let bps = bytes as f64 * 8.0 / secs;
        self.fast.sample(secs, bps);
        self.slow.sample(secs, bps);
        Some(self.estimate())
    }

    pub(crate) fn estimate(&self) -> u64 {
        self.fast.get().min(self.slow.get()).max(0.0) as u64
    }
}

// ---------------------------------------------------------------------------
// Switch decision
// ---------------------------------------------------------------------------

/// Shaka Player `abr.switchInterval`: the least time between two choices,
/// measured from the last switch or pipeline (re)start.
pub(crate) const SWITCH_INTERVAL: Duration = Duration::from_secs(8);

/// A down-switch waits while the buffer would last this long even at the
/// current estimate (see [`buffer_carries_rung`]).
pub(crate) const DOWN_HOLD_HORIZON_MS: i64 = 30_000;

/// Buffer an up-switch needs (ExoPlayer `minDurationForQualityIncreaseMs`).
/// The switch keeps the buffer, so this is only the cushion that must exist
/// before quality goes up at all (a cold start, right after a seek).
pub(crate) fn upswitch_min_buffer_ms(_target_ms: i64) -> i64 {
    4_000
}

/// Below this much buffer a wanted down-switch is urgent: it no longer waits
/// for the switch interval, and the buffer is no longer trusted to carry the
/// current rung. A quarter of the target, 4-8 s.
pub(crate) fn down_floor_ms(target_ms: i64) -> i64 {
    (target_ms / 4).clamp(4_000, 8_000)
}

/// Whether the buffer can carry the rung being played through a dip.
///
/// At an estimate `r` times the rung's bitrate, the buffer drains at
/// `1 - r` seconds per second, so it lasts `ahead / (1 - r)`. While that is
/// at least [`DOWN_HOLD_HORIZON_MS`] (and the buffer is above the down floor)
/// the dip is the buffer's job, not a reason to drop quality. A full 30 s
/// buffer rides out a dip to 70 % of the rung until it is down to ~9 s; a
/// collapse to 10 % switches at once. This is what stops a link that wobbles
/// around a rung from switching down and back up every few seconds: the old
/// rule switched down the moment the estimate dipped, with 30 s in the bank.
pub(crate) fn buffer_carries_rung(current_bps: u64, estimate_bps: u64, ahead_ms: i64, target_ms: i64) -> bool {
    if ahead_ms < down_floor_ms(target_ms) || current_bps == 0 {
        return false;
    }
    let r = estimate_bps as f64 / current_bps as f64;
    if r >= 1.0 {
        return true;
    }
    ahead_ms as f64 / (1.0 - r) >= DOWN_HOLD_HORIZON_MS as f64
}

/// The rate of a download still in flight: `received` bytes in `elapsed`.
/// `None` for the first second (a fresh request is mostly round trip).
pub(crate) fn inflight_rate_bps(received: u64, elapsed: Duration) -> Option<u64> {
    (elapsed >= Duration::from_secs(1)).then(|| (received as f64 * 8.0 / elapsed.as_secs_f64()) as u64)
}

/// The estimate a decision uses: the EWMA, or — while the buffer is below
/// the down floor — the rate of the video download in flight when that is
/// lower.
///
/// The EWMA learns only from finished downloads, so a link that collapses
/// mid-segment is invisible until that segment is in: 16 s for a 6 s 720p
/// segment at 1.2 Mb/s, while the buffer runs dry and the rung stays (seen
/// on a Google TV Streamer). The rate so far says it at once. Only when the
/// buffer is low: above the floor a slow segment is the buffer's to carry,
/// and acting on every slow stretch adds switches (network simulation,
/// `fast wobble`). hls.js checks the same in its abandon rules.
pub(crate) fn effective_estimate(
    estimate_bps: u64,
    in_flight: Option<(u64, Duration)>,
    ahead_ms: i64,
    target_ms: i64,
) -> u64 {
    if ahead_ms >= down_floor_ms(target_ms) {
        return estimate_bps;
    }
    match in_flight.and_then(|(received, elapsed)| inflight_rate_bps(received, elapsed)) {
        Some(rate) => rate.min(estimate_bps),
        None => estimate_bps,
    }
}

/// Least buffer an up-switch keeps when it splices early (see
/// [`upswitch_keep_ms`]).
pub(crate) const UP_KEEP_MS: i64 = 20_000;
/// Estimate over the new rung's bitrate an early splice requires: the
/// default up-switch safety factor, also when the host lowers its own.
pub(crate) const UP_KEEP_RATIO: f64 = 1.43;

/// Where an up-switch splices: `Some(keep)` = NEW takes over `keep` ms ahead
/// of the playhead and the lower-quality media past it is fetched again at
/// the new rung; `None` = at the end of the buffer.
///
/// Splicing at the end of the buffer never re-downloads anything, but after a
/// long dip the buffer is full of the dip's quality and the better picture
/// shows only once all of it has played (up to 30 s). When the link carries
/// the new rung with a wide margin, part of that buffer is cheap to replace:
/// with the estimate at `r` times the rung, the buffer grows by `r - 1`
/// seconds a second from `keep` on. `keep` stays the cushion for a link that
/// collapses right after the switch, and never less than three times NEW's
/// first segment takes to download. Not worth it for less than two segments
/// of gain.
pub(crate) fn upswitch_keep_ms(ahead_ms: i64, segment_ms: i64, new_bps: u64, estimate_bps: u64) -> Option<i64> {
    upswitch_keep_with(UP_KEEP_MS, UP_KEEP_RATIO, ahead_ms, segment_ms, new_bps, estimate_bps)
}

fn upswitch_keep_with(
    min_keep_ms: i64,
    ratio: f64,
    ahead_ms: i64,
    segment_ms: i64,
    new_bps: u64,
    estimate_bps: u64,
) -> Option<i64> {
    if new_bps == 0 || segment_ms <= 0 || (estimate_bps as f64) < new_bps as f64 * ratio {
        return None;
    }
    let first_segment_ms = (segment_ms as f64 * new_bps as f64 / estimate_bps as f64) as i64;
    let keep = min_keep_ms.max(3 * first_segment_ms);
    (ahead_ms - keep >= 2 * segment_ms).then_some(keep)
}

/// Up-switch back-off after flapping.
///
/// An up-switch that is followed by a down-switch within [`Self::FLAP_WINDOW`]
/// was a mistake the link will likely repeat (a Wi-Fi that is good for 20 s
/// and bad for 20 s). Each such reversal doubles the time after a
/// down-switch before the ladder may be climbed again, from
/// [`Self::BASE_HOLD`] up to [`Self::MAX_HOLD`]; an up-switch that survives
/// the window resets it. Times are offsets from an arbitrary epoch so the
/// rule is testable without a clock.
#[derive(Clone, Copy, Debug)]
pub(crate) struct UpSwitchBackoff {
    hold: Duration,
    last_down: Option<Duration>,
    last_up: Option<Duration>,
}

impl Default for UpSwitchBackoff {
    fn default() -> Self {
        Self { hold: Self::BASE_HOLD, last_down: None, last_up: None }
    }
}

impl UpSwitchBackoff {
    pub(crate) const BASE_HOLD: Duration = Duration::from_secs(15);
    pub(crate) const MAX_HOLD: Duration = Duration::from_secs(120);
    pub(crate) const FLAP_WINDOW: Duration = Duration::from_secs(60);

    pub(crate) fn record(&mut self, up: bool, now: Duration) {
        if up {
            self.last_up = Some(now);
        } else {
            let reversed = self.last_up.is_some_and(|u| now.saturating_sub(u) < Self::FLAP_WINDOW);
            if reversed {
                self.hold = (self.hold * 2).min(Self::MAX_HOLD);
            }
            self.last_down = Some(now);
        }
    }

    /// Whether an up-switch is allowed at `now`.
    pub(crate) fn allows_up(&mut self, now: Duration) -> bool {
        // An up-switch that held for the whole window: the link is fine
        // again, forget the earlier flapping.
        if let Some(u) = self.last_up {
            let after_last_down = self.last_down.is_none_or(|d| u > d);
            if after_last_down && now.saturating_sub(u) >= Self::FLAP_WINDOW {
                self.hold = Self::BASE_HOLD;
            }
        }
        self.last_down.is_none_or(|d| now.saturating_sub(d) >= self.hold)
    }

    /// Current wait after a down-switch (for logs).
    pub(crate) fn hold(&self) -> Duration {
        self.hold
    }
}

/// Everything one ABR decision looks at.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AbrInput<'a> {
    /// Bitrates of the eligible rungs, any order.
    pub bandwidths_bps: &'a [u64],
    /// Index (into `bandwidths_bps`) of the rung being played; `None` when
    /// it is not among the eligible rungs (a profile change, a pixel cap).
    pub current: Option<usize>,
    /// Bitrate of the rung being played, eligible or not.
    pub current_bps: u64,
    pub estimate_bps: u64,
    pub safety_factor: f32,
    /// Downloaded media ahead of the playhead.
    pub buffer_ahead_ms: i64,
    /// What the buffer fills to (the configured target, or less when the
    /// byte cap is the tighter limit at this bitrate).
    pub buffer_target_ms: i64,
    /// Since the last switch or pipeline (re)start; `None` = no limit.
    pub since_last_switch: Option<Duration>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AbrDecision {
    Stay,
    Switch { to: usize, up: bool },
    /// A switch is wanted but not now; why, for the debug log.
    Deferred { to: usize, why: &'static str },
}

/// One ABR decision: [`pick_representation`] for the rung the estimate asks
/// for, then the gates that keep a fluctuating link from flapping:
/// - up: the switch interval, a buffer of [`upswitch_min_buffer_ms`], and
///   the [`UpSwitchBackoff`] after a reversed up-switch;
/// - down: held while [`buffer_carries_rung`]; the switch interval applies
///   only while the buffer is above [`down_floor_ms`] — below it the
///   down-switch is urgent and goes at once.
pub(crate) fn decide(input: &AbrInput, backoff: &mut UpSwitchBackoff, now: Duration) -> AbrDecision {
    let Some(pick) = pick_representation(input.bandwidths_bps, input.estimate_bps, input.safety_factor, input.current)
    else {
        return AbrDecision::Stay;
    };
    let Some(cur) = input.current.filter(|&c| c < input.bandwidths_bps.len()) else {
        // The rung being played is no longer eligible: leave it, only
        // minding the buffer when that means going up.
        let up = input.bandwidths_bps[pick] > input.current_bps;
        if up && input.buffer_ahead_ms < upswitch_min_buffer_ms(input.buffer_target_ms) {
            return AbrDecision::Deferred { to: pick, why: "buffer too thin to go up" };
        }
        return AbrDecision::Switch { to: pick, up };
    };
    if pick == cur {
        return AbrDecision::Stay;
    }
    let cur_bw = input.bandwidths_bps[cur];
    let up = input.bandwidths_bps[pick] > cur_bw;
    let in_interval = input.since_last_switch.is_some_and(|t| t < SWITCH_INTERVAL);
    if up {
        if in_interval {
            return AbrDecision::Deferred { to: pick, why: "switch interval" };
        }
        if input.buffer_ahead_ms < upswitch_min_buffer_ms(input.buffer_target_ms) {
            return AbrDecision::Deferred { to: pick, why: "buffer too thin to go up" };
        }
        if !backoff.allows_up(now) {
            return AbrDecision::Deferred { to: pick, why: "up-switch back-off after flapping" };
        }
        return AbrDecision::Switch { to: pick, up: true };
    }
    if buffer_carries_rung(cur_bw, input.estimate_bps, input.buffer_ahead_ms, input.buffer_target_ms) {
        return AbrDecision::Deferred { to: pick, why: "buffer carries the dip" };
    }
    if in_interval && input.buffer_ahead_ms >= down_floor_ms(input.buffer_target_ms) {
        return AbrDecision::Deferred { to: pick, why: "switch interval" };
    }
    AbrDecision::Switch { to: pick, up: false }
}

/// Decoder-overload detector behind the ABR pixel cap.
///
/// A bandwidth-only ABR climbs to whatever the link carries. On a device
/// whose decoder cannot keep up with that rung (an iPhone SE at 2160p
/// decodes ~13 fps and drops 10+ frames a second for the rest of playback)
/// nothing ever brought it back down: the bandwidth estimate says the rung
/// fits. hls.js answers this with `capLevelOnFPSDrop`; this is the same idea
/// on the per-second counters the sync loop already keeps: for `STRIKES`
/// consecutive ticks the frames dropped as late must be at least
/// `DROP_RATIO` of the frames presented, while at least `MIN_DECODED`
/// frames a second still get presented. Whether the decoder or the render
/// path is what cannot keep up does not matter: the rung is too heavy for
/// this device, and the bandwidth estimate will never say so. A tick with
/// almost nothing presented (a hidden browser tab on its 250 ms fallback, a
/// stall) is not a measurement and never counts as a strike.
#[derive(Debug, Default)]
pub(crate) struct DecodeOverloadDetector {
    rung: Option<u32>,
    decoded: u64,
    dropped: u64,
    strikes: u8,
}

impl DecodeOverloadDetector {
    pub(crate) const STRIKES: u8 = 3;
    /// Dropped ≥ this share of the decoded frames in a tick.
    pub(crate) const DROP_RATIO: f64 = 0.25;
    /// Fewer presented frames than this in a tick is a stall or a hidden
    /// tab, not a measurement.
    const MIN_DECODED: u64 = 8;

    /// One ABR tick (~1 s): the pipeline's cumulative frame counters and the
    /// representation they belong to. `true` once the device has been shown
    /// unable to keep up with `rung`.
    pub(crate) fn observe(&mut self, rung: u32, decoded_total: u64, dropped_total: u64) -> bool {
        if self.rung != Some(rung) || decoded_total < self.decoded {
            // New rung, or a rebuilt pipeline with fresh counters: take the
            // baseline. The tick that contains the switch itself drops the
            // frames OLD left behind and must not count against NEW.
            self.rung = Some(rung);
            self.decoded = decoded_total;
            self.dropped = dropped_total;
            self.strikes = 0;
            return false;
        }
        let decoded = decoded_total - self.decoded;
        let dropped = dropped_total.saturating_sub(self.dropped);
        self.decoded = decoded_total;
        self.dropped = dropped_total;
        let overloaded =
            decoded >= Self::MIN_DECODED && dropped as f64 >= Self::DROP_RATIO * decoded as f64;
        self.strikes = if overloaded { self.strikes + 1 } else { 0 };
        if self.strikes >= Self::STRIKES {
            self.strikes = 0;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// iPhone SE at 2160p: ~13 presented, ~11 dropped per second.
    #[test]
    fn overload_trips_after_three_bad_ticks() {
        let mut d = DecodeOverloadDetector::default();
        assert!(!d.observe(0, 100, 0)); // baseline on the new rung
        assert!(!d.observe(0, 113, 11));
        assert!(!d.observe(0, 127, 22));
        assert!(d.observe(0, 140, 35));
        // Re-armed afterwards: no immediate second verdict.
        assert!(!d.observe(0, 153, 46));
    }

    #[test]
    fn a_hidden_tab_or_a_stall_is_not_a_measurement() {
        // Hidden browser tab: ~4 frames a second reach the screen on the
        // 250 ms fallback, everything else is dropped as late.
        let mut d = DecodeOverloadDetector::default();
        d.observe(0, 0, 0);
        for i in 1..=6 {
            assert!(!d.observe(0, 4 * i, 20 * i));
        }
        // A stall: next to nothing presented, next to nothing dropped.
        for i in 1..=5 {
            assert!(!d.observe(0, 24 + 2 * i, 120 + 2 * i));
        }
    }

    #[test]
    fn a_clean_tick_resets_the_strikes_and_a_switch_takes_a_baseline() {
        let mut d = DecodeOverloadDetector::default();
        d.observe(0, 0, 0);
        assert!(!d.observe(0, 13, 11));
        assert!(!d.observe(0, 26, 22));
        assert!(!d.observe(0, 50, 22)); // clean second: strikes back to 0
        assert!(!d.observe(0, 63, 33));
        assert!(!d.observe(0, 76, 44));
        // The switch to rung 1 (same counters, OLD's leftovers dropped) is a
        // baseline, never a strike.
        assert!(!d.observe(1, 80, 60));
        assert!(!d.observe(1, 93, 71));
        assert!(!d.observe(1, 106, 82));
        assert!(d.observe(1, 119, 93));
    }

    #[test]
    fn a_rebuilt_pipeline_with_fresh_counters_takes_a_baseline() {
        let mut d = DecodeOverloadDetector::default();
        d.observe(0, 500, 10);
        assert!(!d.observe(0, 513, 21));
        assert!(!d.observe(0, 3, 2)); // counters restarted: baseline, no strike
        assert!(!d.observe(0, 16, 13));
        assert!(!d.observe(0, 29, 24));
        assert!(d.observe(0, 42, 35));
    }

    #[test]
    fn picks_highest_within_budget() {
        let bw = [1_000_000, 3_000_000, 5_000_000, 8_000_000];
        // 5 Mbps EWMA, 1.25 safety → budget = 4 Mbps → pick 3 Mbps.
        assert_eq!(pick_representation(&bw, 5_000_000, 1.25, None), Some(1));
    }

    #[test]
    fn falls_back_to_lowest_when_starved() {
        let bw = [3_000_000, 5_000_000];
        // 1 Mbps EWMA → nothing fits → return lowest.
        assert_eq!(pick_representation(&bw, 1_000_000, 1.25, None), Some(0));
        // Even when a higher rung is playing: below the stay threshold too.
        assert_eq!(pick_representation(&bw, 1_000_000, 1.25, Some(1)), Some(0));
    }

    #[test]
    fn handles_empty() {
        assert_eq!(pick_representation(&[], 5_000_000, 1.25, None), None);
    }

    #[test]
    fn down_switches_only_once_the_current_rung_stops_fitting() {
        // The Streamer trace: 8 Mbps and 14 Mbps rungs, the estimate
        // hovering around 14 × 1.25 = 17.5 Mbps. Without hysteresis every
        // 8 s tick flipped between them.
        let bw = [8_000_000, 14_000_000];
        let trace = [19_532_001u64, 15_870_719, 17_603_956, 17_466_348, 19_455_411, 17_045_096, 18_604_157, 16_059_807];
        let mut cur = pick_representation(&bw, trace[0], 1.25, None).unwrap();
        assert_eq!(cur, 1, "19.5 Mbps takes the 14 Mbps rung");
        let mut switches = 0;
        for &ewma in &trace[1..] {
            let next = pick_representation(&bw, ewma, 1.25, Some(cur)).unwrap();
            if next != cur {
                switches += 1;
                cur = next;
            }
        }
        // 14 Mbps fits 0.95 × every estimate in the trace (min 15.9 Mbps),
        // so the rung is kept throughout.
        assert_eq!(switches, 0);
        // Once the estimate really drops below the rung, the down-switch
        // fires (9.8 Mbps × 0.95 < 14 Mbps → 8 Mbps).
        assert_eq!(pick_representation(&bw, 9_827_177, 1.25, Some(1)), Some(0));
        // And the same rule on the way back up: 10.9 Mbps / 1.25 < 14 Mbps
        // → stays on 8 Mbps; a real recovery to 20 Mbps takes 14 Mbps.
        assert_eq!(pick_representation(&bw, 10_894_718, 1.25, Some(0)), Some(0));
        assert_eq!(pick_representation(&bw, 20_000_000, 1.25, Some(0)), Some(1));
    }

    // ---- throughput estimate ----

    fn mbps(x: f64) -> u64 {
        (x * 1_000_000.0) as u64
    }

    /// `bytes` downloaded at `rate_mbps`.
    fn dl(e: &mut BandwidthEstimator, bytes: usize, rate_mbps: f64) -> Option<u64> {
        e.sample(bytes, Duration::from_secs_f64(bytes as f64 * 8.0 / (rate_mbps * 1e6)))
    }

    #[test]
    fn estimate_starts_at_the_first_sample() {
        let mut e = BandwidthEstimator::default();
        let est = dl(&mut e, 2_000_000, 8.0).unwrap();
        assert!((est as f64 - 8e6).abs() < 1e3, "{est}");
    }

    #[test]
    fn tiny_and_zero_samples_do_not_count() {
        let mut e = BandwidthEstimator::default();
        dl(&mut e, 2_000_000, 8.0);
        assert_eq!(e.sample(10_000, Duration::from_millis(80)), None, "a round trip, not a rate");
        assert_eq!(e.sample(1_000_000, Duration::ZERO), None);
        assert!((e.estimate() as f64 - 8e6).abs() < 1e3);
    }

    #[test]
    fn a_drop_lands_fast_a_rise_slowly() {
        let mut e = BandwidthEstimator::default();
        for _ in 0..10 {
            dl(&mut e, 3_000_000, 20.0); // 1.2 s each
        }
        // One segment at a third of the rate (3.6 s download) pulls the
        // estimate most of the way down through the fast average.
        let after_drop = dl(&mut e, 3_000_000, 6.0).unwrap();
        assert!(after_drop < mbps(10.0), "{after_drop}");
        // Back at 20 Mbps: one good segment does not undo it - the slow
        // average still remembers the dip.
        let after_one_good = dl(&mut e, 3_000_000, 20.0).unwrap();
        assert!(after_one_good < mbps(15.0), "{after_one_good}");
        for _ in 0..8 {
            dl(&mut e, 3_000_000, 20.0);
        }
        assert!(e.estimate() > mbps(18.0), "recovers on a lasting rise: {}", e.estimate());
    }

    #[test]
    fn a_slow_download_outweighs_a_fast_one() {
        // Same bytes: 0.4 s at 40 Mbps vs 4 s at 4 Mbps. Weighted by time,
        // the estimate sits near the slow one (a per-sample average would
        // say 22 Mbps).
        let mut e = BandwidthEstimator::default();
        dl(&mut e, 2_000_000, 40.0);
        dl(&mut e, 2_000_000, 4.0);
        assert!(e.estimate() < mbps(8.0), "{}", e.estimate());
    }

    // ---- decision gates ----

    const LADDER: [u64; 5] = [1_500_000, 3_000_000, 5_000_000, 8_000_000, 14_000_000];

    fn input(current: usize, estimate_mbps: f64, ahead_s: f64, since_switch_s: f64) -> AbrInput<'static> {
        AbrInput {
            bandwidths_bps: &LADDER,
            current: Some(current),
            current_bps: LADDER[current],
            estimate_bps: mbps(estimate_mbps),
            safety_factor: 1.43,
            buffer_ahead_ms: (ahead_s * 1000.0) as i64,
            buffer_target_ms: 30_000,
            since_last_switch: Some(Duration::from_secs_f64(since_switch_s)),
        }
    }

    #[test]
    fn a_full_buffer_rides_out_a_dip() {
        let mut b = UpSwitchBackoff::default();
        let t = Duration::from_secs(100);
        // On 8 Mbps, the estimate dips to 6 (75 %): 28 s of buffer lasts
        // 112 s at that rate - no switch.
        assert!(matches!(decide(&input(3, 6.0, 28.0, 60.0), &mut b, t), AbrDecision::Deferred { .. }));
        // Same dip with 6 s left: switch, and at once (below the floor the
        // switch interval does not apply).
        assert_eq!(decide(&input(3, 6.0, 6.0, 2.0), &mut b, t), AbrDecision::Switch { to: 1, up: false });
        // A collapse to 10 % with 20 s left (lasts ~22 s): switch.
        assert_eq!(decide(&input(3, 0.8, 20.0, 60.0), &mut b, t), AbrDecision::Switch { to: 0, up: false });
    }

    #[test]
    fn up_needs_interval_buffer_and_no_backoff() {
        let mut b = UpSwitchBackoff::default();
        let t = Duration::from_secs(100);
        // 24 Mbps fits 14 × 1.43 = 20 → wants the top rung.
        assert!(matches!(decide(&input(3, 24.0, 20.0, 3.0), &mut b, t), AbrDecision::Deferred { why: "switch interval", .. }));
        assert!(matches!(
            decide(&input(3, 24.0, 3.0, 30.0), &mut b, t),
            AbrDecision::Deferred { why: "buffer too thin to go up", .. }
        ));
        assert_eq!(decide(&input(3, 24.0, 20.0, 30.0), &mut b, t), AbrDecision::Switch { to: 4, up: true });
        // Right after a down-switch: held back.
        b.record(false, t);
        assert!(matches!(
            decide(&input(3, 24.0, 20.0, 30.0), &mut b, t + Duration::from_secs(10)),
            AbrDecision::Deferred { why: "up-switch back-off after flapping", .. }
        ));
        assert!(matches!(decide(&input(3, 24.0, 20.0, 30.0), &mut b, t + Duration::from_secs(16)), AbrDecision::Switch { .. }));
    }

    #[test]
    fn backoff_doubles_on_reversal_and_resets_after_a_good_spell() {
        let s = Duration::from_secs;
        let mut b = UpSwitchBackoff::default();
        b.record(true, s(0));
        b.record(false, s(20)); // reversed within the window
        assert_eq!(b.hold(), s(30));
        assert!(!b.allows_up(s(45)));
        assert!(b.allows_up(s(50)));
        b.record(true, s(50));
        b.record(false, s(70));
        assert_eq!(b.hold(), s(60));
        b.record(true, s(130));
        b.record(false, s(150));
        assert_eq!(b.hold(), s(120));
        b.record(true, s(270));
        b.record(false, s(290));
        assert_eq!(b.hold(), UpSwitchBackoff::MAX_HOLD, "capped");
        // An up-switch that holds for a minute: forgiven.
        b.record(true, s(410));
        assert!(b.allows_up(s(480)));
        assert_eq!(b.hold(), UpSwitchBackoff::BASE_HOLD);
    }

    #[test]
    fn a_slow_download_in_flight_counts_once_the_buffer_is_low() {
        let slow = Some((1_200_000, Duration::from_secs(8))); // 1.2 Mb/s
        // Buffer above the floor (7.5 s of a 30 s target): the estimate.
        assert_eq!(effective_estimate(5_800_000, slow, 9_000, 30_000), 5_800_000);
        // Below it: the download's own rate.
        assert_eq!(effective_estimate(5_800_000, slow, 5_000, 30_000), 1_200_000);
        // A fast one never raises the estimate.
        assert_eq!(effective_estimate(1_000_000, slow, 5_000, 30_000), 1_000_000);
        // The first second is mostly the round trip.
        assert_eq!(effective_estimate(5_800_000, Some((100, Duration::from_millis(900))), 5_000, 30_000), 5_800_000);
    }

    #[test]
    fn up_keeps_the_whole_buffer_unless_the_gain_is_worth_it() {
        // 28 s ahead, 4 s segments, 14 Mbps rung on a 30 Mbps estimate:
        // keep UP_KEEP_MS, re-fetch the rest at the better rung.
        assert_eq!(upswitch_keep_ms(28_000, 4_000, 14_000_000, 30_000_000), Some(UP_KEEP_MS));
        // Little buffer past the keep: not worth the re-download.
        assert_eq!(upswitch_keep_ms(UP_KEEP_MS + 4_000, 4_000, 14_000_000, 30_000_000), None);
        // The estimate barely carries the rung: everything stays.
        assert_eq!(upswitch_keep_ms(28_000, 4_000, 14_000_000, 19_000_000), None);
    }

    // ---- network simulation: old vs new ABR ----
    //
    // A playhead, a download frontier and a 30 s buffer, segments of 4 s,
    // a link whose rate follows a trace, an RTT per request and an audio
    // segment beside every video one. A switch discards the buffer past the
    // next segment boundary, like the supervisor's swap does. The old
    // controller is the code this replaced: a per-sample EWMA (alpha 1/8)
    // fed by audio and video, `pick_representation`, an 8 s switch interval
    // for both directions and a 4 s up-switch buffer gate.

    #[derive(Clone, Copy, PartialEq, Debug)]
    struct Ctrl {
        /// The replaced estimator and decision rules.
        old: bool,
        /// A switch splices at the end of the buffer (`SoftSwitch::
        /// at_buffer_end`) instead of the next boundary.
        keep_buffer: bool,
        /// With `keep_buffer`, an up-switch may splice earlier (`upswitch_keep`):
        /// (least kept ms, estimate / rung ratio required).
        up_keep: Option<(i64, f64)>,
        /// The rate of the download in flight counts when the buffer is
        /// low (`effective_estimate`), and a down-switch abandons OLD's
        /// segment in flight (an up-switch lets it finish).
        inflight: bool,
    }
    const OLD: Ctrl = Ctrl { old: true, keep_buffer: false, up_keep: None, inflight: false };
    /// What ships: new rules, switches at the end of the buffer, an
    /// up-switch with a comfortable margin earlier.
    const NEW: Ctrl = Ctrl { old: false, keep_buffer: true, up_keep: Some((UP_KEEP_MS, UP_KEEP_RATIO)), inflight: true };

    #[derive(Debug, Default)]
    struct SimResult {
        switches: u32,
        up_down_reversals: u32,
        stall_s: f64,
        mean_mbps: f64,
        wasted_mb: f64,
        log: Vec<String>,
    }

    /// Deterministic noise in [0, 1).
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> f64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    fn simulate(ctrl: Ctrl, trace: &dyn Fn(f64) -> f64, secs: f64) -> SimResult {
        const DT: f64 = 0.05;
        const SEG: f64 = 4.0;
        const TARGET: f64 = 30.0;
        const RTT: f64 = 0.06;
        const AUDIO_BYTES: f64 = 64_000.0;
        let ladder = LADDER;
        let mut res = SimResult::default();
        let mut cur = 2usize; // the host starts in the middle
        // Buffered segments: (media end time, rung).
        let mut buf: std::collections::VecDeque<(f64, usize)> = Default::default();
        let mut play = 0.0f64;
        let mut frontier = 0.0f64;
        let mut stalled = true;
        // In-flight video download: (rung, bytes left, started, total bytes).
        let mut dl: Option<(usize, f64, f64, f64)> = None;
        let mut est = BandwidthEstimator::default();
        let mut old_ewma = 0u64;
        let mut total_bytes = 0u64;
        let mut backoff = UpSwitchBackoff::default();
        let mut last_switch: Option<f64> = None;
        let mut last_dir_up: Option<bool> = None;
        let mut played_bits = 0.0;
        let mut played_s = 0.0;
        let mut t = 0.0;
        let mut next_tick = 1.0;
        let old_sample = |ewma: &mut u64, bytes: f64, secs: f64| {
            let bps = (bytes * 8.0 / secs) as u64;
            *ewma = if *ewma == 0 { bps } else { (*ewma * 7 + bps) / 8 };
        };
        while t < secs {
            let rate = trace(t);
            // Download.
            if dl.is_none() && frontier - play < TARGET {
                let bytes = ladder[cur] as f64 * SEG / 8.0;
                dl = Some((cur, bytes, t, bytes));
            }
            if let Some((rung, left, started, total)) = dl.as_mut() {
                if t - *started >= RTT {
                    *left -= rate * DT / 8.0;
                }
                if *left <= 0.0 {
                    let elapsed = t - *started;
                    frontier += SEG;
                    buf.push_back((frontier, *rung));
                    total_bytes += *total as u64;
                    match ctrl {
                        _ if !ctrl.old => {
                            est.sample(*total as usize, Duration::from_secs_f64(elapsed));
                        }
                        _ => {
                            old_sample(&mut old_ewma, *total, elapsed);
                            // The audio segment that went down beside it.
                            old_sample(&mut old_ewma, AUDIO_BYTES, RTT + AUDIO_BYTES * 8.0 / rate.max(1.0));
                        }
                    }
                    dl = None;
                }
            }
            // Playback.
            let ahead = frontier - play;
            if stalled && ahead >= 2.0 {
                stalled = false;
            }
            if !stalled && ahead <= 0.0 {
                stalled = true;
            }
            if stalled {
                if t > 1.0 {
                    res.stall_s += DT;
                }
            } else {
                play += DT;
                while buf.front().is_some_and(|&(end, _)| end <= play) {
                    buf.pop_front();
                }
                if let Some(&(_, rung)) = buf.front() {
                    played_bits += ladder[rung] as f64 * DT;
                    played_s += DT;
                }
            }
            // ABR tick, 1 Hz.
            if stalled && t > 1.0 && (t / DT).round() as u64 % 20 == 0 {
                res.log.push(format!("t={t:6.1} stalled, link {:5.2}", rate / 1e6));
            }
            if t >= next_tick {
                next_tick += 1.0;
                let ahead_ms = ((frontier - play) * 1000.0) as i64;
                let since = last_switch.map(|s| Duration::from_secs_f64(t - s));
                // What a download still in flight says about the link.
                let est_eff = if ctrl.inflight {
                    let in_flight = dl.map(|(_, left, started, total)| {
                        ((total - left.max(0.0)) as u64, Duration::from_secs_f64(t - started))
                    });
                    effective_estimate(est.estimate(), in_flight, ahead_ms, (TARGET * 1000.0) as i64)
                } else {
                    est.estimate()
                };
                let switch_to = if total_bytes < 128_000 {
                    None
                } else {
                    match ctrl {
                        _ if !ctrl.old => {
                            let inp = AbrInput {
                                bandwidths_bps: &ladder,
                                current: Some(cur),
                                current_bps: ladder[cur],
                                estimate_bps: est_eff,
                                safety_factor: 1.43,
                                buffer_ahead_ms: ahead_ms,
                                buffer_target_ms: (TARGET * 1000.0) as i64,
                                since_last_switch: since,
                            };
                            match decide(&inp, &mut backoff, Duration::from_secs_f64(t)) {
                                AbrDecision::Switch { to, up } => {
                                    backoff.record(up, Duration::from_secs_f64(t));
                                    Some(to)
                                }
                                _ => None,
                            }
                        }
                        _ => {
                            let pick = pick_representation(&ladder, old_ewma, 1.43, Some(cur)).unwrap();
                            let interval_ok = since.is_none_or(|s| s >= SWITCH_INTERVAL);
                            let up_ok = ladder[pick] < ladder[cur] || ahead_ms >= 4_000;
                            (pick != cur && interval_ok && up_ok).then_some(pick)
                        }
                    }
                };
                if let Some(to) = switch_to {
                    let up = ladder[to] > ladder[cur];
                    if last_dir_up.is_some_and(|was_up| was_up != up) {
                        res.up_down_reversals += 1;
                    }
                    last_dir_up = Some(up);
                    res.switches += 1;
                    let est_now = match ctrl {
                        _ if !ctrl.old => est_eff,
                        _ => old_ewma,
                    };
                    // Discard everything past the next boundary; an
                    // up-switch takes the one after when NEW's first
                    // segment cannot be there in time (supervisor "lead").
                    let mut boundary = ((play / SEG).floor() + 1.0) * SEG;
                    if up {
                        let need = (ladder[to] as f64 * SEG / est_now.max(1) as f64) * 1.3;
                        if boundary - play < need {
                            boundary += SEG;
                        }
                    }
                    if ctrl.keep_buffer {
                        boundary = f64::INFINITY;
                        if let (true, Some((keep_ms, ratio))) = (up, ctrl.up_keep) {
                            let ahead_ms = ((frontier - play) * 1000.0) as i64;
                            if let Some(k) = upswitch_keep_with(
                                keep_ms,
                                ratio,
                                ahead_ms,
                                (SEG * 1000.0) as i64,
                                ladder[to],
                                est_now,
                            ) {
                                // The first segment that starts at or after it.
                                boundary = ((play + k as f64 / 1000.0) / SEG).ceil() * SEG;
                            }
                        }
                    }
                    boundary = boundary.min(frontier.max(play));
                    res.log.push(format!(
                        "t={t:6.1} {} -> {} est {:5.2} link {:5.2} ahead {:4.1}s",
                        ladder[cur] / 100_000,
                        ladder[to] / 100_000,
                        est_now as f64 / 1e6,
                        rate / 1e6,
                        frontier - play
                    ));
                    while buf.back().is_some_and(|&(end, _)| end > boundary) {
                        let (_, rung) = buf.pop_back().unwrap();
                        res.wasted_mb += ladder[rung] as f64 * SEG / 8e6;
                    }
                    // The supervisor's soft end at or below the segment
                    // in flight abandons it (download_task).
                    if boundary < frontier || (ctrl.inflight && !up && boundary >= frontier) {
                        if let Some((_, left, _, total)) = dl.take() {
                            res.wasted_mb += (total - left.max(0.0)) / 1e6;
                        }
                    }
                    frontier = frontier.min(boundary);
                    cur = to;
                    last_switch = Some(t);
                }
            }
            t += DT;
        }
        res.mean_mbps = played_bits / played_s.max(1.0) / 1e6;
        res
    }

    #[derive(Debug, Default)]
    struct Totals {
        runs: u32,
        switches: u32,
        reversals: u32,
        stall_s: f64,
        runs_with_stall: u32,
        mean_mbps: f64,
        wasted_mb: f64,
    }

    impl Totals {
        fn add(&mut self, r: &SimResult) {
            self.runs += 1;
            self.switches += r.switches;
            self.reversals += r.up_down_reversals;
            self.stall_s += r.stall_s;
            self.runs_with_stall += (r.stall_s > 0.5) as u32;
            self.mean_mbps += r.mean_mbps;
            self.wasted_mb += r.wasted_mb;
        }
    }

    const SEEDS: u64 = 20;

    /// The variants of `compare` the assertions look at.
    struct Compared {
        old: Totals,
        new: Totals,
        all_at_end: Totals,
        no_inflight: Totals,
    }

    /// Every variant over `SEEDS` noise seeds of one scenario; returns the
    /// totals of the old controller and of the shipped one.
    fn compare(name: &str, scenario: &dyn Fn(u64) -> Box<dyn Fn(f64) -> f64>, secs: f64) -> Compared {
        let variants = [
            ("old", OLD),
            ("new", NEW),
            // The new rules alone, still splicing at the next boundary: on
            // their own they trade switches for stalls.
            ("new rules, old splice", Ctrl { keep_buffer: false, ..NEW }),
            // Every switch at the end of the buffer, up-switches too.
            ("all at buffer end", Ctrl { up_keep: None, ..NEW }),
            // Decisions on finished downloads only.
            ("no in-flight rate", Ctrl { inflight: false, ..NEW }),
        ];
        let verbose = std::env::var("ABR_SIM_LOG").is_ok();
        let mut out = Vec::new();
        for (n, c) in variants {
            let mut tot = Totals::default();
            for seed in 1..=SEEDS {
                let trace = scenario(seed);
                let r = simulate(c, &*trace, secs);
                if verbose && seed == 1 {
                    println!("{name} {n} seed 1:");
                    for l in &r.log {
                        println!("    {l}");
                    }
                }
                tot.add(&r);
            }
            println!(
                "{name:12} {n:22} switches {:4} reversals {:4} stall {:6.1}s (runs {:2}/{}) mean {:5.2} Mb/s wasted {:7.0} MB",
                tot.switches,
                tot.reversals,
                tot.stall_s,
                tot.runs_with_stall,
                tot.runs,
                tot.mean_mbps / tot.runs as f64,
                tot.wasted_mb
            );
            out.push(tot);
        }
        let mut it = out.into_iter();
        let (old, new) = (it.next().unwrap(), it.next().unwrap());
        let _old_splice = it.next().unwrap();
        Compared { old, new, all_at_end: it.next().unwrap(), no_inflight: it.next().unwrap() }
    }

    fn noise(seed: u64, lo: f64, hi: f64) -> Vec<f64> {
        let mut l = Lcg(seed);
        (0..4000).map(|_| lo + (hi - lo) * l.next()).collect()
    }

    /// Home Wi-Fi swinging 4.5-13.5 Mbps over 25 s with ±30 % noise per
    /// half second.
    fn fast_wobble(seed: u64) -> Box<dyn Fn(f64) -> f64> {
        let n = noise(seed, 0.7, 1.3);
        let phase = seed as f64 * 3.7;
        Box::new(move |t: f64| {
            9e6 * (1.0 + 0.5 * (2.0 * std::f64::consts::PI * (t + phase) / 25.0).sin())
                * n[(t * 2.0) as usize % n.len()]
        })
    }

    /// Wi-Fi that is good (22 Mbps) and poor (7 Mbps) for half a minute at a
    /// time: the "keeps switching back and forth" report.
    fn slow_swings(seed: u64) -> Box<dyn Fn(f64) -> f64> {
        let n = noise(seed, 0.8, 1.2);
        let phase = seed as f64 * 2.3;
        Box::new(move |t: f64| {
            let good = ((t + phase) / 30.0) as u64 % 2 == 0;
            (if good { 22e6 } else { 7e6 }) * n[(t * 2.0) as usize % n.len()]
        })
    }

    /// Mobile/LTE: a random walk between 2 and 20 Mbps, a step every 2 s.
    fn random_walk(seed: u64) -> Box<dyn Fn(f64) -> f64> {
        let mut l = Lcg(seed * 977);
        let mut v = 10e6f64;
        let steps: Vec<f64> = (0..2000)
            .map(|_| {
                v = (v * (0.75 + 0.5 * l.next())).clamp(2e6, 20e6);
                v
            })
            .collect();
        Box::new(move |t: f64| steps[(t / 2.0) as usize % steps.len()])
    }

    /// 20 Mbps, a drop to 3 Mbps for a minute, back to 20 (±10 % noise).
    fn drop_and_recovery(seed: u64) -> Box<dyn Fn(f64) -> f64> {
        let n = noise(seed, 0.9, 1.1);
        Box::new(move |t: f64| (if (120.0..180.0).contains(&t) { 3e6 } else { 20e6 }) * n[(t * 2.0) as usize % n.len()])
    }

    /// A link swinging hard, 8 and 2.5 Mbps for 20 s each (±10 %): the dip
    /// is below the rung the good phase reaches, and a segment started in
    /// the good phase lands deep in the dip.
    fn deep_swings(seed: u64) -> Box<dyn Fn(f64) -> f64> {
        let n = noise(seed, 0.9, 1.1);
        let phase = seed as f64 * 3.1;
        Box::new(move |t: f64| {
            let good = ((t + phase) / 20.0) as u64 % 2 == 0;
            (if good { 8e6 } else { 2.5e6 }) * n[(t * 2.0) as usize % n.len()]
        })
    }

    /// A fat link with ±10 % noise.
    fn steady(seed: u64) -> Box<dyn Fn(f64) -> f64> {
        let n = noise(seed, 0.9, 1.1);
        Box::new(move |t: f64| 30e6 * n[(t * 2.0) as usize % n.len()])
    }

    // The figures each scenario printed when this landed (20 seeds, totals):
    //
    //                 switches     stall         mean Mb/s   discarded
    //                 old   new    old     new   old   new   old      new
    // slow swings     602    51    110 s   16 s  6.97  7.88  11.1 GB  131 MB
    // random walk     100   118    124 s   23 s  2.63  3.64   842 MB  319 MB
    // fast wobble      14    39     34 s   34 s  5.00  5.33    38 MB   74 MB
    // drop             97   100    209 s  1.4 s  7.42  6.90   705 MB  302 MB
    // deep swings      30    44    152 s   78 s  3.03  3.06    42 MB   36 MB
    // steady           20    20      0      0  13.64 13.64     0      0
    //
    // "new" discards on an early up-splice (`upswitch_keep_ms`) and when a
    // down-switch abandons the segment in flight. Without the in-flight rate
    // (`effective_estimate`) deep swings stall 128 s. The price left is in
    // "drop": the estimate climbs back slower than the old one, so the
    // better rung comes later after a dip.

    #[test]
    fn sim_slow_swings() {
        let Compared { old, new, .. } = compare("slow swings", &slow_swings, 900.0);
        assert!(new.switches * 4 <= old.switches, "old {} vs new {} switches", old.switches, new.switches);
        assert!(new.stall_s * 3.0 <= old.stall_s, "old {:.1} vs new {:.1} s stalled", old.stall_s, new.stall_s);
        assert!(new.wasted_mb * 20.0 <= old.wasted_mb, "old {:.0} vs new {:.0} MB discarded", old.wasted_mb, new.wasted_mb);
    }

    #[test]
    fn sim_random_walk() {
        let Compared { old, new, .. } = compare("random walk", &random_walk, 900.0);
        assert!(new.stall_s * 2.0 <= old.stall_s, "old {:.1} vs new {:.1} s stalled", old.stall_s, new.stall_s);
        assert!(new.mean_mbps >= old.mean_mbps);
    }

    #[test]
    fn sim_fast_wobble() {
        let Compared { old, new, .. } = compare("fast wobble", &fast_wobble, 600.0);
        assert!(new.stall_s <= old.stall_s);
        assert!(new.mean_mbps >= old.mean_mbps);
    }

    #[test]
    fn sim_drop_and_recovery() {
        let Compared { old, new, all_at_end, .. } = compare("drop", &drop_and_recovery, 400.0);
        assert!(new.stall_s * 10.0 <= old.stall_s, "old {:.1} vs new {:.1} s stalled", old.stall_s, new.stall_s);
        // The early up-splice: the better rung sooner after the dip, at no
        // extra stall.
        assert!(new.mean_mbps >= all_at_end.mean_mbps + 0.2, "{:.2} vs {:.2}", new.mean_mbps, all_at_end.mean_mbps);
        assert!(new.stall_s <= all_at_end.stall_s);
    }

    #[test]
    fn sim_deep_swings() {
        let Compared { old, new, no_inflight, .. } = compare("deep swings", &deep_swings, 900.0);
        assert!(new.stall_s * 1.5 <= old.stall_s, "old {:.1} vs new {:.1} s stalled", old.stall_s, new.stall_s);
        // The rate of the download in flight is what catches a dip that
        // lands mid-segment.
        assert!(
            new.stall_s * 1.4 <= no_inflight.stall_s,
            "without it {:.1} vs new {:.1} s stalled",
            no_inflight.stall_s,
            new.stall_s
        );
    }

    #[test]
    fn sim_steady_link_reaches_the_top() {
        let Compared { old, new, .. } = compare("steady", &steady, 300.0);
        assert_eq!(new.stall_s, 0.0);
        assert!(new.mean_mbps >= old.mean_mbps * 0.98);
    }

    // ---- AbrVideoProfile filter tests ----

    fn make_rep(id: u32, codecs: &str, hdr10: bool, dolby_vision: bool) -> VideoRepresentation {
        use crate::tracks::segment::Segment;
        let empty_seg = Segment::new(&String::new(), &String::new(), 0, 0, None, None, None)
            .expect("test stub segment");
        VideoRepresentation {
            id,
            base_url: String::new(),
            file_url: String::new(),
            segment_init: empty_seg.clone(),
            segment_range: empty_seg,
            segments: Vec::new(),
            bandwidth: 1_000_000,
            codecs: codecs.to_string(),
            mime_type: "video/mp4".to_string(),
            width: 1920,
            height: 1080,
            sar: String::new(),
            hdr10,
            dolby_vision,
        }
    }

    #[test]
    fn adaptive_lets_everything_playable_through() {
        let reps = vec![
            make_rep(1, "hvc1.1.6.L120.90", false, false),
            make_rep(2, "hvc1.2.4.L120.90", true, false),
            make_rep(3, "dvh1.05.06", false, true),
            make_rep(4, "dvh1.08.06", false, true),
        ];
        let idx = AbrVideoProfile::Adaptive.filter_indices(&reps);
        // DV profile 5 (IPTPQc2, no compatible base layer) is never
        // eligible; profile 8 plays via its HDR10-compatible BL.
        assert_eq!(idx, vec![0, 1, 3]);
    }

    #[test]
    fn sdr_only_drops_hdr_and_dv() {
        let reps = vec![
            make_rep(1, "hvc1.1.6.L120.90", false, false),
            make_rep(2, "hvc1.2.4.L120.90", true, false),
            make_rep(3, "dvh1.05.06", false, true),
        ];
        let idx = AbrVideoProfile::SdrOnly.filter_indices(&reps);
        assert_eq!(idx, vec![0]);
    }

    #[test]
    fn hdr_preferred_filters_to_hdr_when_present() {
        let reps = vec![
            make_rep(1, "hvc1.1.6.L120.90", false, false),
            make_rep(2, "hvc1.2.4.L120.90", true, false),
        ];
        let idx = AbrVideoProfile::HdrPreferred.filter_indices(&reps);
        assert_eq!(idx, vec![1]);
    }

    #[test]
    fn hdr_preferred_falls_back_when_no_hdr() {
        let reps = vec![
            make_rep(1, "hvc1.1.6.L120.90", false, false),
            make_rep(2, "avc1.64001f", false, false),
        ];
        let idx = AbrVideoProfile::HdrPreferred.filter_indices(&reps);
        assert_eq!(idx, vec![0, 1]);
    }

    #[test]
    fn locked_depth_8_keeps_sdr_only() {
        let reps = vec![
            make_rep(1, "hvc1.1.6.L120.90", false, false),
            make_rep(2, "hvc1.2.4.L120.90", true, false),
        ];
        let idx = AbrVideoProfile::LockedDepth(8).filter_indices(&reps);
        assert_eq!(idx, vec![0]);
    }

    #[test]
    fn locked_depth_10_keeps_main10_only() {
        let reps = vec![
            make_rep(1, "hvc1.1.6.L120.90", false, false),
            make_rep(2, "hvc1.2.4.L120.90", true, false),
            make_rep(3, "dvh1.08.06", false, true),
        ];
        let idx = AbrVideoProfile::LockedDepth(10).filter_indices(&reps);
        // Both Main10 (id 2) and Dolby Vision profile 8 (id 3) are 10-bit.
        assert_eq!(idx, vec![1, 2]);
    }

    #[test]
    fn dv_profile_5_never_eligible() {
        let reps = vec![
            make_rep(1, "dvh1.05.06", false, true),
            make_rep(2, "dvhe.08.06", false, true),
        ];
        assert_eq!(AbrVideoProfile::Adaptive.filter_indices(&reps), vec![1]);
        assert_eq!(AbrVideoProfile::HdrPreferred.filter_indices(&reps), vec![1]);
        assert_eq!(AbrVideoProfile::LockedDepth(10).filter_indices(&reps), vec![1]);
    }
}

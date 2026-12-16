//! Platform-neutral half of audio passthrough: which access units go to the
//! bitstream output and where silence is needed ([`AuAligner`]), the silent
//! access units themselves ([`silent_au`]), and the IEC 61937 bursts an HDMI
//! link carries them in ([`pack_burst`]; Android's AudioTrack packs its own).
//!
//! A passthrough output counts what it plays from the first access unit, and
//! the clock takes that as "media time since the seek target". So the first
//! unit must BE the one at the target, and no unit may be missing later:
//! nothing downstream can pad compressed audio the way `AudioAligner` pads
//! PCM. Tracks whose audio starts after the video (copied E-AC-3 Atmos, which
//! the packaging cannot pad either) would otherwise play early by the whole
//! gap until the next seek.

#![cfg_attr(not(any(target_os = "android", target_os = "windows")), allow(dead_code))]

/// Samples per channel in one AC-3 / E-AC-3 access unit of an mp4 sample
/// (6 blocks of 256; ETSI TS 102 366 Annex F fixes it for E-AC-3 too).
pub const SAMPLES_PER_AU: u32 = 1536;

/// Codec of a passthrough track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitstreamCodec {
    Ac3,
    /// `atmos`: the stream carries Joint Object Coding (Dolby Atmos). The
    /// bytes are sent the same way; outputs that know the format are told.
    Eac3 { atmos: bool },
}

impl BitstreamCodec {
    /// From the manifest's `codecs`; `None` = not a passthrough codec.
    pub fn from_codecs(codecs: &str, atmos: bool) -> Option<Self> {
        match codecs {
            "ac-3" => Some(Self::Ac3),
            "ec-3" => Some(Self::Eac3 { atmos }),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ac3 => "AC-3",
            Self::Eac3 { atmos: false } => "E-AC-3",
            Self::Eac3 { atmos: true } => "E-AC-3 Atmos",
        }
    }
}

/// What the bitstream output is opened for.
#[derive(Clone, Copy, Debug)]
pub struct BitstreamFormat {
    pub codec: BitstreamCodec,
    pub sample_rate: u32,
    pub channels: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuAction {
    /// Before the target, or a repeat of what was already written.
    Drop,
    /// Write it, after this many silent access units.
    Write { silent_before: u32 },
}

/// Keeps the access units written to a bitstream output continuous on the
/// media axis, in whole units (the only granularity there is): what is written
/// starts no further than half a unit (16 ms) from its media time.
pub struct AuAligner {
    target_us: i64,
    au_us: i64,
    /// Media time the next unit written will be heard at, once aligned.
    next_us: Option<i64>,
}

impl AuAligner {
    /// Longest mid-stream gap filled with silence; beyond it the timestamps
    /// jumped and the stream is re-anchored (as in `AudioAligner`).
    const MAX_GAP_US: i64 = 5_000_000;

    /// `target_us`: absolute media time playback starts at.
    pub fn new(target_us: i64, sample_rate: u32) -> Self {
        Self {
            target_us,
            au_us: SAMPLES_PER_AU as i64 * 1_000_000 / sample_rate.max(1) as i64,
            next_us: None,
        }
    }

    /// Duration of one access unit, µs.
    pub fn au_us(&self) -> i64 {
        self.au_us
    }

    /// Whole units nearest to `us` (`us` >= 0).
    fn units(&self, us: i64) -> i64 {
        (us + self.au_us / 2) / self.au_us
    }

    /// What to do with the unit at absolute media time `pts_us`.
    pub fn plan(&mut self, pts_us: i64) -> AuAction {
        let Some(next) = self.next_us else {
            let late = pts_us - self.target_us;
            if late < -self.au_us / 2 {
                return AuAction::Drop;
            }
            let silent = self.units(late.max(0));
            self.next_us = Some(self.target_us + (silent + 1) * self.au_us);
            return AuAction::Write { silent_before: silent as u32 };
        };
        let off = pts_us - next;
        if off.abs() > Self::MAX_GAP_US {
            self.next_us = Some(pts_us + self.au_us);
            return AuAction::Write { silent_before: 0 };
        }
        // Three quarters of a unit: above the half a unit the start can be
        // off by plus timestamp rounding, below one lost or repeated unit.
        let tolerance = self.au_us * 3 / 4;
        if off < -tolerance {
            return AuAction::Drop;
        }
        let silent = if off > tolerance { self.units(off) } else { 0 };
        self.next_us = Some(next + (silent + 1) * self.au_us);
        AuAction::Write { silent_before: silent as u32 }
    }
}

/// One access unit of digital silence in the track's codec (48 kHz; made with
/// FFmpeg's encoder from `anullsrc`). `None` for a rate there is none for.
pub fn silent_au(format: &BitstreamFormat) -> Option<&'static [u8]> {
    if format.sample_rate != 48_000 {
        return None;
    }
    let surround = format.channels > 2;
    Some(match (format.codec, surround) {
        (BitstreamCodec::Eac3 { .. }, true) => include_bytes!("../../../assets/audio/silent_eac3_6ch.bin"),
        (BitstreamCodec::Eac3 { .. }, false) => include_bytes!("../../../assets/audio/silent_eac3_2ch.bin"),
        (BitstreamCodec::Ac3, true) => include_bytes!("../../../assets/audio/silent_ac3_6ch.bin"),
        (BitstreamCodec::Ac3, false) => include_bytes!("../../../assets/audio/silent_ac3_2ch.bin"),
    })
}

/// Rate of the 16-bit stereo link the bursts travel on: E-AC-3 needs four
/// times its sample rate (HDMI only; S/PDIF stops at AC-3).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn link_rate(format: &BitstreamFormat) -> u32 {
    match format.codec {
        BitstreamCodec::Ac3 => format.sample_rate,
        BitstreamCodec::Eac3 { .. } => format.sample_rate * 4,
    }
}

/// Link frames (4 bytes each) of one burst, i.e. of one access unit.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn burst_frames(codec: BitstreamCodec) -> u32 {
    match codec {
        BitstreamCodec::Ac3 => SAMPLES_PER_AU,
        BitstreamCodec::Eac3 { .. } => SAMPLES_PER_AU * 4,
    }
}

/// Wrap one access unit in an IEC 61937 data burst (little-endian 16-bit
/// words): preamble Pa Pb Pc Pd, the payload as big-endian words, zeros up to
/// the repetition period. `None` when it does not fit or is not a sync frame.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn pack_burst(codec: BitstreamCodec, au: &[u8]) -> Option<Vec<u8>> {
    const HEADER: usize = 8;
    let size = burst_frames(codec) as usize * 4;
    if au.len() < 6 || au[..2] != [0x0B, 0x77] || HEADER + au.len() > size {
        return None;
    }
    // IEC 61937-3: AC-3 is type 1 with bsmod in bits 8-10 and its length in
    // bits; E-AC-3 is type 21 with its length in bytes.
    let (pc, pd) = match codec {
        BitstreamCodec::Ac3 => (0x01 | ((au[5] & 0x7) as u16) << 8, (au.len() * 8) as u16),
        BitstreamCodec::Eac3 { .. } => (0x15, au.len() as u16),
    };
    let mut out = Vec::with_capacity(size);
    for word in [0xF872u16, 0x4E1F, pc, pd] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    for pair in au.chunks(2) {
        out.push(pair.get(1).copied().unwrap_or(0));
        out.push(pair[0]);
    }
    out.resize(size, 0);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AU: i64 = 32_000;
    const WRITE: AuAction = AuAction::Write { silent_before: 0 };

    #[test]
    fn audio_starting_with_the_video_is_written_as_it_is() {
        let mut al = AuAligner::new(0, 48_000);
        // -5.3 ms: an encoder's priming after the edit list
        for i in 0..500 {
            assert_eq!(al.plan(i * AU - 5_333), WRITE, "unit {i}");
        }
    }

    #[test]
    fn audio_starting_late_is_preceded_by_silence() {
        // 0.5 s late, on an origin other than zero: 16 units = 512 ms, the
        // nearest whole number. Without them it played 0.5 s early.
        let mut al = AuAligner::new(7_979_000, 48_000);
        assert_eq!(al.plan(8_479_000), AuAction::Write { silent_before: 16 });
        for i in 1..500 {
            assert_eq!(al.plan(8_479_000 + i * AU), WRITE, "unit {i}");
        }
    }

    #[test]
    fn a_seek_starts_at_the_unit_nearest_to_the_target() {
        for target in (1_000_000..1_040_000).step_by(1_000) {
            let mut al = AuAligner::new(target, 48_000);
            let first = (0..100)
                .map(|i| i * AU)
                .find(|&pts| al.plan(pts) != AuAction::Drop)
                .unwrap();
            assert!((first - target).abs() <= AU / 2, "target {target}, first {first}");
            assert_eq!(al.plan(first + AU), WRITE);
        }
    }

    #[test]
    fn a_lost_unit_is_replaced_and_a_repeated_one_dropped() {
        let mut al = AuAligner::new(0, 48_000);
        assert_eq!(al.plan(0), WRITE);
        assert_eq!(al.plan(0), AuAction::Drop);
        assert_eq!(al.plan(2 * AU), AuAction::Write { silent_before: 1 });
        assert_eq!(al.plan(3 * AU), WRITE);
    }

    #[test]
    fn millisecond_timestamps_and_a_timeline_jump() {
        let mut al = AuAligner::new(0, 48_000);
        for i in 0..100i64 {
            // A source remuxed from Matroska: +-1 ms
            assert_eq!(al.plan(i * AU + [0, 1_000, -1_000][i as usize % 3]), WRITE);
        }
        assert_eq!(al.plan(60_000_000), WRITE, "a jump is not 57 s of silence");
        assert_eq!(al.plan(60_000_000 + AU), WRITE);
    }

    #[test]
    fn silent_units_are_whole_sync_frames() {
        for channels in [2, 6, 8] {
            for codec in [BitstreamCodec::Ac3, BitstreamCodec::Eac3 { atmos: false }] {
                let au = silent_au(&BitstreamFormat { codec, sample_rate: 48_000, channels }).unwrap();
                assert_eq!(au[..2], [0x0B, 0x77]);
                // bsid: 8 = AC-3, 16 = E-AC-3
                assert_eq!(au[5] >> 3, if codec == BitstreamCodec::Ac3 { 8 } else { 16 });
                assert!(pack_burst(codec, au).is_some());
            }
        }
        let codec = BitstreamCodec::Ac3;
        assert!(silent_au(&BitstreamFormat { codec, sample_rate: 44_100, channels: 6 }).is_none());
    }

    #[test]
    fn bursts_have_the_iec61937_layout() {
        let au = [0x0B, 0x77, 0xFF, 0x04, 0x84, 0x3F, 0xAA];
        let burst = pack_burst(BitstreamCodec::Eac3 { atmos: true }, &au).unwrap();
        assert_eq!(burst.len(), 24_576);
        assert_eq!(burst[..8], [0x72, 0xF8, 0x1F, 0x4E, 0x15, 0x00, 0x07, 0x00]);
        assert_eq!(burst[8..16], [0x77, 0x0B, 0x04, 0xFF, 0x3F, 0x84, 0x00, 0xAA]);
        assert!(burst[16..].iter().all(|&b| b == 0));

        // AC-3: bsmod 7 in Pc, length in bits
        let burst = pack_burst(BitstreamCodec::Ac3, &au).unwrap();
        assert_eq!(burst.len(), 6_144);
        assert_eq!(burst[4..8], [0x01, 0x07, 56, 0x00]);

        assert!(pack_burst(BitstreamCodec::Ac3, &[0; 100]).is_none(), "not a sync frame");
        let mut big = vec![0u8; 6_144];
        big[..2].copy_from_slice(&[0x0B, 0x77]);
        assert!(pack_burst(BitstreamCodec::Ac3, &big).is_none(), "does not fit");
    }

    /// Against FFmpeg's `spdif` muxer, on real Atmos: `BITSTREAM_REF_DIR` holds
    /// `ref.eac3` and `ref.spdif` (`ffmpeg -i x -map 0:a -c copy -f ...`).
    #[test]
    fn bursts_match_ffmpeg() {
        let Ok(dir) = std::env::var("BITSTREAM_REF_DIR") else { return };
        let es = std::fs::read(format!("{dir}/ref.eac3")).unwrap();
        let spdif = std::fs::read(format!("{dir}/ref.spdif")).unwrap();
        let au_len = es.len() / (spdif.len() / 24_576);
        let ours: Vec<u8> = es
            .chunks(au_len)
            .flat_map(|au| pack_burst(BitstreamCodec::Eac3 { atmos: true }, au).unwrap())
            .collect();
        assert!(ours == spdif);
    }
}

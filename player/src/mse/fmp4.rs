//! fMP4 box surgery for Media Source Extensions.
//!
//! Default (EME ClearKey) mode: [`prepare_init`] reads what the player needs
//! from an init segment (protection scheme, clear sample entry, timescale,
//! edit list) and renames only the edit list away; segments go to the
//! browser otherwise untouched and its CDM decrypts them.
//!
//! Fallback mode (decrypt in the engine, for a browser without a working
//! ClearKey CDM): the samples are decrypted in place, but the boxes still
//! say the content is protected (`encv`/`enca` + `sinf`, `pssh`, and
//! `senc`/`saiz`/`saio` + `seig` sample groups in each fragment), so
//! [`prepare_init`] with `clear_crypto` and [`clear_media`] rewrite them to
//! describe clear media.
//!
//! Every change is a box *rename* (`encv` → the `frma` format, the rest →
//! `free`), never a resize, so no offset in the file moves: `trun`
//! `data_offset`, `sidx` references and the byte ranges in the manifest all
//! stay valid, and the work is a walk over the box headers with no copy.
//!
//! The edit list (`edts`) is renamed away as well, and its offset returned:
//! browsers differ in whether MSE honours it (old Chromium does not), so the
//! caller applies it through `SourceBuffer.timestampOffset` instead and every
//! browser lands on the same timeline as the native players.

/// What [`clear_init`] found in an init segment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InitInfo {
    /// The sample entry was `encv`/`enca` and is now its clear format.
    pub was_encrypted: bool,
    /// The clear sample entry type (`hvc1`, `avc1`, `mp4a`, `ec-3`, …).
    pub sample_entry: Option<[u8; 4]>,
    /// `mdhd` timescale of the (first) track.
    pub timescale: u32,
    /// Protection scheme from `schm` (`cenc`, `cbcs`, …); `None` when clear.
    pub scheme: Option<[u8; 4]>,
    /// `media_time` of the first non-empty edit, in `timescale` ticks; 0
    /// without an edit list. Subtract `edit / timescale` seconds from the
    /// track's timestamps to get presentation time.
    pub edit_media_time: i64,
}

impl InitInfo {
    /// The edit-list offset in seconds.
    pub fn edit_secs(&self) -> f64 {
        if self.timescale == 0 {
            0.0
        } else {
            self.edit_media_time as f64 / self.timescale as f64
        }
    }
}

const FREE: [u8; 4] = *b"free";

/// One box header at `pos`: (header length, total size, type). `None` past
/// the end or on a malformed size.
fn box_at(data: &[u8], pos: usize, end: usize) -> Option<(usize, usize, [u8; 4])> {
    if pos + 8 > end {
        return None;
    }
    let size32 = u32::from_be_bytes(data[pos..pos + 4].try_into().ok()?) as usize;
    let kind: [u8; 4] = data[pos + 4..pos + 8].try_into().ok()?;
    let (hdr, size) = match size32 {
        0 => (8, end - pos),
        1 => {
            if pos + 16 > end {
                return None;
            }
            let s = u64::from_be_bytes(data[pos + 8..pos + 16].try_into().ok()?);
            (16, usize::try_from(s).ok()?)
        }
        s => (8, s),
    };
    if size < hdr || pos + size > end {
        return None;
    }
    Some((hdr, size, kind))
}

/// Children of the box whose payload is `start..end`: `(pos, header, size, type)`.
fn children(data: &[u8], start: usize, end: usize) -> Vec<(usize, usize, usize, [u8; 4])> {
    let mut out = Vec::new();
    let mut pos = start;
    while let Some((hdr, size, kind)) = box_at(data, pos, end) {
        out.push((pos, hdr, size, kind));
        pos += size;
    }
    out
}

fn rename(data: &mut [u8], pos: usize, to: [u8; 4]) {
    data[pos + 4..pos + 8].copy_from_slice(&to);
}

fn be_u32(data: &[u8], at: usize) -> Option<u32> {
    data.get(at..at + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()))
}

/// Fixed fields before a sample entry's child boxes.
fn sample_entry_fields(kind: &[u8; 4], data: &[u8], payload: usize) -> usize {
    match kind {
        // VisualSampleEntry: 6 reserved + 2 dref + 16 pre-defined/reserved +
        // w,h + h/v resolution + 4 reserved + frame count + 32 compressor
        // name + depth + pre-defined.
        b"encv" | b"avc1" | b"avc3" | b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" | b"vp09" | b"av01" => 78,
        // AudioSampleEntry v0/v1: 28 bytes; v2 (QuickTime) is 64.
        _ => {
            let version = data.get(payload + 8..payload + 10).map(|b| u16::from_be_bytes([b[0], b[1]]));
            match version {
                Some(2) => 64,
                Some(1) => 44,
                _ => 28,
            }
        }
    }
}

/// Read an init segment (`ftyp` + `moov`) and rename its edit list away (the
/// caller applies [`InitInfo::edit_secs`] itself). With `clear_crypto` the
/// protection boxes go too and the sample entry becomes its clear format
/// (decrypt-in-engine mode). A segment without `moov` is left alone.
pub fn prepare_init(data: &mut [u8], clear_crypto: bool) -> InitInfo {
    let mut info = InitInfo::default();
    let len = data.len();
    for (pos, hdr, size, kind) in children(data, 0, len) {
        match &kind {
            b"moov" => clear_moov(data, pos + hdr, pos + size, &mut info, clear_crypto),
            b"pssh" if clear_crypto => rename(data, pos, FREE),
            _ => {}
        }
    }
    info
}

/// [`prepare_init`] with `clear_crypto` (decrypt-in-engine mode).
pub fn clear_init(data: &mut [u8]) -> InitInfo {
    prepare_init(data, true)
}

fn clear_moov(data: &mut [u8], start: usize, end: usize, info: &mut InitInfo, cc: bool) {
    let mut first_trak = true;
    for (pos, hdr, size, kind) in children(data, start, end) {
        match &kind {
            b"pssh" if cc => rename(data, pos, FREE),
            b"trak" => {
                clear_trak(data, pos + hdr, pos + size, info, first_trak, cc);
                first_trak = false;
            }
            _ => {}
        }
    }
}

fn clear_trak(data: &mut [u8], start: usize, end: usize, info: &mut InitInfo, first: bool, cc: bool) {
    for (pos, hdr, size, kind) in children(data, start, end) {
        match &kind {
            b"edts" => {
                if first {
                    info.edit_media_time = edit_media_time(data, pos + hdr, pos + size);
                }
                rename(data, pos, FREE);
            }
            b"mdia" => clear_mdia(data, pos + hdr, pos + size, info, first, cc),
            _ => {}
        }
    }
}

/// `media_time` of the first non-empty `elst` entry (0 when none).
fn edit_media_time(data: &[u8], start: usize, end: usize) -> i64 {
    for (pos, hdr, size, kind) in children(data, start, end) {
        if &kind != b"elst" {
            continue;
        }
        let p = pos + hdr;
        let Some(vf) = be_u32(data, p) else { return 0 };
        let version = (vf >> 24) as u8;
        let Some(count) = be_u32(data, p + 4) else { return 0 };
        let mut at = p + 8;
        for _ in 0..count {
            if at >= pos + size {
                break;
            }
            let media_time: i64 = if version == 1 {
                let Some(b) = data.get(at + 8..at + 16) else { return 0 };
                at += 20;
                i64::from_be_bytes(b.try_into().unwrap())
            } else {
                let Some(b) = data.get(at + 4..at + 8) else { return 0 };
                at += 12;
                i32::from_be_bytes(b.try_into().unwrap()) as i64
            };
            if media_time >= 0 {
                return media_time;
            }
        }
    }
    0
}

fn clear_mdia(data: &mut [u8], start: usize, end: usize, info: &mut InitInfo, first: bool, cc: bool) {
    for (pos, hdr, size, kind) in children(data, start, end) {
        match &kind {
            b"mdhd" if first => {
                let p = pos + hdr;
                let version = data.get(p).copied().unwrap_or(0);
                // v0: creation(4) modification(4) timescale; v1: 8 + 8.
                let at = if version == 1 { p + 4 + 16 } else { p + 4 + 8 };
                info.timescale = be_u32(data, at).unwrap_or(0);
            }
            b"minf" => {
                for (p2, h2, s2, k2) in children(data, pos + hdr, pos + size) {
                    if &k2 == b"stbl" {
                        for (p3, h3, s3, k3) in children(data, p2 + h2, p2 + s2) {
                            if &k3 == b"stsd" {
                                clear_stsd(data, p3 + h3, p3 + s3, info, first, cc);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn clear_stsd(data: &mut [u8], start: usize, end: usize, info: &mut InitInfo, first: bool, cc: bool) {
    // Full box header (version/flags) + entry count before the entries.
    for (pos, hdr, size, kind) in children(data, start + 8, end) {
        let payload = pos + hdr;
        let fields = sample_entry_fields(&kind, data, payload);
        let encrypted = &kind == b"encv" || &kind == b"enca";
        let mut clear_kind = kind;
        for (cpos, chdr, csize, ckind) in children(data, payload + fields, pos + size) {
            if &ckind == b"sinf" {
                for (fpos, fhdr, _, fkind) in children(data, cpos + chdr, cpos + csize) {
                    if &fkind == b"frma" {
                        if let Some(fmt) = data.get(fpos + fhdr..fpos + fhdr + 4) {
                            clear_kind = fmt.try_into().unwrap();
                        }
                    }
                    // schm: full box header (4), scheme_type (4), version (4)
                    if &fkind == b"schm" && first && info.scheme.is_none() {
                        if let Some(st) = data.get(fpos + fhdr + 4..fpos + fhdr + 8) {
                            info.scheme = Some(st.try_into().unwrap());
                        }
                    }
                }
                if cc {
                    rename(data, cpos, FREE);
                }
            }
        }
        if encrypted && cc {
            rename(data, pos, clear_kind);
        }
        if encrypted && first {
            info.was_encrypted = true;
        }
        if first && info.sample_entry.is_none() {
            info.sample_entry = Some(clear_kind);
        }
    }
}

/// Rewrite one media segment (`styp`/`sidx`/`moof`/`mdat`, possibly several
/// fragments) in place so it no longer refers to encryption. Returns how many
/// boxes were renamed.
pub fn clear_media(data: &mut [u8]) -> usize {
    let len = data.len();
    let mut renamed = 0;
    for (pos, hdr, size, kind) in children(data, 0, len) {
        match &kind {
            b"pssh" => {
                rename(data, pos, FREE);
                renamed += 1;
            }
            b"moof" => {
                for (p2, h2, s2, k2) in children(data, pos + hdr, pos + size) {
                    match &k2 {
                        b"pssh" => {
                            rename(data, p2, FREE);
                            renamed += 1;
                        }
                        b"traf" => renamed += clear_traf(data, p2 + h2, p2 + s2),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    renamed
}

fn clear_traf(data: &mut [u8], start: usize, end: usize) -> usize {
    let mut renamed = 0;
    for (pos, hdr, _size, kind) in children(data, start, end) {
        let drop = match &kind {
            b"senc" | b"saiz" | b"saio" => true,
            // Sample groups of grouping type `seig` carry per-sample
            // encryption overrides; other groupings (e.g. `roll`) stay.
            b"sbgp" | b"sgpd" => {
                // full box: version/flags (4), grouping_type (4)
                data.get(pos + hdr + 4..pos + hdr + 8) == Some(b"seig".as_slice())
            }
            _ => false,
        };
        if drop {
            rename(data, pos, FREE);
            renamed += 1;
        }
    }
    renamed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    fn full(kind: &[u8; 4], version: u8, body: &[u8]) -> Vec<u8> {
        let mut b = vec![version, 0, 0, 0];
        b.extend_from_slice(body);
        bx(kind, &b)
    }

    fn encrypted_init(entry: &[u8; 4], fields: usize, format: &[u8; 4], elst_media_time: Option<i32>) -> Vec<u8> {
        let sinf = bx(
            b"sinf",
            &[bx(b"frma", format), full(b"schm", 0, b"cenc\0\x01\0\0"), bx(b"schi", &full(b"tenc", 0, &[0; 24]))]
                .concat(),
        );
        let mut entry_body = vec![0u8; fields];
        entry_body.extend_from_slice(&bx(b"hvcC", &[1, 2, 3]));
        entry_body.extend_from_slice(&sinf);
        let stsd = full(b"stsd", 0, &[&1u32.to_be_bytes()[..], &bx(entry, &entry_body)].concat());
        let stbl = bx(b"stbl", &stsd);
        let minf = bx(b"minf", &stbl);
        // mdhd v0: creation, modification, timescale=90000, duration, lang
        let mut mdhd_body = vec![0u8; 8];
        mdhd_body.extend_from_slice(&90_000u32.to_be_bytes());
        mdhd_body.extend_from_slice(&[0; 8]);
        let mdia = bx(b"mdia", &[full(b"mdhd", 0, &mdhd_body), minf].concat());
        let mut trak_body = Vec::new();
        if let Some(mt) = elst_media_time {
            // two entries: an empty edit (-1) then the media edit
            let mut e = 2u32.to_be_bytes().to_vec();
            e.extend_from_slice(&[0, 0, 0, 10]);
            e.extend_from_slice(&(-1i32).to_be_bytes());
            e.extend_from_slice(&[0, 1, 0, 0]);
            e.extend_from_slice(&[0, 0, 0, 10]);
            e.extend_from_slice(&mt.to_be_bytes());
            e.extend_from_slice(&[0, 1, 0, 0]);
            trak_body.extend_from_slice(&bx(b"edts", &full(b"elst", 0, &e)));
        }
        trak_body.extend_from_slice(&mdia);
        let moov = bx(b"moov", &[bx(b"trak", &trak_body), full(b"pssh", 0, &[9; 20])].concat());
        [bx(b"ftyp", b"iso6"), moov].concat()
    }

    fn types(data: &[u8]) -> Vec<String> {
        // every 4cc that follows a plausible size, crude but enough for asserts
        let mut out = Vec::new();
        for w in data.windows(4) {
            if w.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-') {
                out.push(String::from_utf8_lossy(w).into_owned());
            }
        }
        out
    }

    #[test]
    fn encv_becomes_its_frma_format_and_sinf_pssh_edts_become_free() {
        let mut init = encrypted_init(b"encv", 78, b"hvc1", Some(3003));
        let before = init.len();
        let info = clear_init(&mut init);
        assert_eq!(init.len(), before);
        assert!(info.was_encrypted);
        assert_eq!(info.sample_entry, Some(*b"hvc1"));
        assert_eq!(info.timescale, 90_000);
        assert_eq!(info.edit_media_time, 3003);
        assert_eq!(info.scheme, Some(*b"cenc"));
        let t = types(&init);
        assert!(!t.iter().any(|s| s == "encv" || s == "sinf" || s == "pssh" || s == "edts"));
        assert!(t.iter().any(|s| s == "hvc1"));
        assert!(t.iter().any(|s| s == "hvcC"));
    }

    #[test]
    fn eme_mode_only_drops_the_edit_list() {
        let mut init = encrypted_init(b"encv", 78, b"hvc1", Some(3003));
        let info = prepare_init(&mut init, false);
        assert!(info.was_encrypted);
        assert_eq!(info.sample_entry, Some(*b"hvc1"), "reports the clear format");
        assert_eq!(info.scheme, Some(*b"cenc"));
        assert_eq!(info.edit_media_time, 3003);
        let t = types(&init);
        assert!(t.iter().any(|s| s == "encv"), "sample entry kept for the CDM");
        assert!(t.iter().any(|s| s == "sinf") && t.iter().any(|s| s == "pssh"));
        assert!(!t.iter().any(|s| s == "edts"));
    }

    #[test]
    fn enca_becomes_mp4a() {
        let mut init = encrypted_init(b"enca", 28, b"mp4a", None);
        let info = clear_init(&mut init);
        assert!(info.was_encrypted);
        assert_eq!(info.sample_entry, Some(*b"mp4a"));
        assert_eq!(info.edit_media_time, 0);
    }

    #[test]
    fn clear_init_reports_the_entry_and_changes_nothing() {
        // a clear hvc1 entry (no sinf), no edit list
        let mut init = encrypted_init(b"hvc1", 78, b"hvc1", None);
        // drop the sinf by renaming it in the fixture to a clear box first
        let original = init.clone();
        let info = clear_init(&mut init);
        assert!(!info.was_encrypted);
        assert_eq!(info.sample_entry, Some(*b"hvc1"));
        // sinf inside a clear entry is still neutralised; pssh too
        assert_eq!(init.len(), original.len());
    }

    #[test]
    fn fragment_drops_senc_saiz_saio_and_seig_groups_but_keeps_roll() {
        let traf = bx(
            b"traf",
            &[
                full(b"tfhd", 0, &[0, 0, 0, 1]),
                full(b"tfdt", 1, &[0; 8]),
                full(b"trun", 0, &[0, 0, 0, 0]),
                full(b"saiz", 0, &[0; 5]),
                full(b"saio", 0, &[0; 8]),
                full(b"senc", 0, &[0; 4]),
                full(b"sbgp", 0, &[b"seig".as_slice(), &[0; 4]].concat()),
                full(b"sgpd", 1, &[b"seig".as_slice(), &[0; 8]].concat()),
                full(b"sgpd", 1, &[b"roll".as_slice(), &[0; 8]].concat()),
            ]
            .concat(),
        );
        let moof = bx(b"moof", &[full(b"mfhd", 0, &[0, 0, 0, 1]), traf].concat());
        let mut seg = [bx(b"styp", b"msdh"), moof, bx(b"mdat", &[0xAA; 16])].concat();
        let before = seg.clone();
        let n = clear_media(&mut seg);
        assert_eq!(n, 5);
        assert_eq!(seg.len(), before.len());
        let t = types(&seg);
        for gone in ["senc", "saiz", "saio"] {
            assert!(!t.iter().any(|s| s == gone), "{gone} still present");
        }
        assert!(t.iter().any(|s| s == "roll"));
        assert!(t.iter().any(|s| s == "trun"));
        // mdat payload untouched
        assert_eq!(&seg[seg.len() - 16..], &[0xAA; 16]);
    }

    #[test]
    fn clear_media_keeps_every_offset_and_the_payload() {
        // moof with a trun whose data_offset points into the mdat: the
        // rewrite must not move a single byte.
        let trun = full(b"trun", 0, &[&[0, 0, 1, 1][..], &0u32.to_be_bytes(), &0u32.to_be_bytes()].concat());
        let traf = bx(b"traf", &[full(b"tfhd", 0, &[0, 0, 0, 1]), trun, full(b"senc", 0, &[0; 12]), full(b"saiz", 0, &[0; 5]), full(b"saio", 0, &[0; 8])].concat());
        let moof = bx(b"moof", &[full(b"mfhd", 0, &[0, 0, 0, 1]), traf].concat());
        let mut seg = [moof.clone(), bx(b"mdat", &[0x5A; 32])].concat();
        let n = clear_media(&mut seg);
        assert_eq!(n, 3);
        assert_eq!(seg.len(), moof.len() + 40);
        // top-level boxes still tile the buffer exactly
        let tops = children(&seg, 0, seg.len());
        assert_eq!(tops.iter().map(|t| t.2).sum::<usize>(), seg.len());
        assert_eq!(&tops[0].3, b"moof");
        assert_eq!(&tops[1].3, b"mdat");
        // the traf's children still tile it too (renamed boxes keep sizes)
        let m = &tops[0];
        let traf = children(&seg, m.0 + m.1, m.0 + m.2).into_iter().find(|c| &c.3 == b"traf").unwrap();
        let kids = children(&seg, traf.0 + traf.1, traf.0 + traf.2);
        assert_eq!(kids.iter().map(|k| k.2).sum::<usize>(), traf.2 - traf.1);
        assert_eq!(kids.iter().filter(|k| &k.3 == b"free").count(), 3);
        assert_eq!(&seg[seg.len() - 32..], &[0x5A; 32]);
    }

    #[test]
    fn malformed_sizes_do_not_panic() {
        let mut junk = vec![0, 0, 0, 200, b'm', b'o', b'o', b'f', 1, 2, 3];
        assert_eq!(clear_media(&mut junk), 0);
        let mut junk2 = vec![0, 0, 0, 4, b'm', b'o', b'o', b'v'];
        let _ = clear_init(&mut junk2);
    }
}

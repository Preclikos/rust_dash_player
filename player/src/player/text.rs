//! Subtitle track plumbing: host-supplied sidecar tracks and the task that
//! feeds cues to the renderer.

use super::*;

// ---------------------------------------------------------------------------
// Subtitle (WebVTT) pipeline
// ---------------------------------------------------------------------------

/// Why a subtitle track did not load; `text_play` returns it and the player
/// reports it as [`PlayerEvent::SubtitleTrackFailed`].
#[derive(Debug)]
pub(super) struct SubtitleLoadError {
    pub kind: PlayerErrorKind,
    pub detail: String,
}

impl std::fmt::Display for SubtitleLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl Error for SubtitleLoadError {}

impl SubtitleLoadError {
    /// A download of `what` that failed with the HTTP client's error `e`.
    fn fetch(what: &str, e: impl std::fmt::Display) -> Box<Self> {
        let detail = format!("{what}: {e}");
        Box::new(Self { kind: request_error_kind(&detail), detail })
    }

    fn other(detail: String) -> Box<Self> {
        Box::new(Self { kind: PlayerErrorKind::Other, detail })
    }
}

/// The error kind of a failed request, from the HTTP client's error text
/// (`http <status>` for a refused request, `interceptor…` for the host's
/// interceptor, anything else is the network).
pub(super) fn request_error_kind(detail: &str) -> PlayerErrorKind {
    let status = detail.match_indices("http ").find_map(|(i, _)| {
        let digits = detail[i + 5..].get(..3)?;
        digits.bytes().all(|b| b.is_ascii_digit()).then(|| digits.parse().ok()).flatten()
    });
    match status {
        Some(status) => PlayerErrorKind::Http { status },
        None if detail.contains("interceptor") => PlayerErrorKind::Interceptor,
        None => PlayerErrorKind::Network,
    }
}

/// Turn a parsed sidecar file into the track pair the rest of the player
/// speaks: one representation carrying the cues, wrapped in its own
/// adaptation set (a sidecar file has its own language and role, which is
/// exactly what an adaptation set is for).
pub(super) fn external_track(
    id: u32,
    parsed: crate::parsers::sidecar::ParsedSidecar,
    options: &ExternalSubtitleOptions,
) -> (crate::tracks::text::TextRepresentation, crate::tracks::text::TextAdaptation) {
    use crate::parsers::sidecar::SubtitleFormat;
    let mime_type = match parsed.format {
        SubtitleFormat::SubRip => "application/x-subrip",
        SubtitleFormat::Ass => "text/x-ssa",
        _ => "text/vtt",
    }
    .to_string();

    let representation = crate::tracks::text::TextRepresentation {
        id,
        // `wvtt` for SubRip too: by this point the cues are parsed and
        // everything downstream only sees WebVTT cues. ASS keeps its own
        // codec — its cues carry the styled event as well.
        codecs: if parsed.format == SubtitleFormat::Ass { "ass" } else { "wvtt" }.to_string(),
        mime_type,
        bandwidth: 0,
        base_url: String::new(),
        file_url: String::new(),
        segment_init: None,
        segment_range: None,
        segments: Vec::new(),
        single_file_url: None,
        external_cues: Some(Arc::new(parsed.cues)),
        fonts: Vec::new(),
    };

    let mut roles = vec!["subtitle".to_string()];
    if options.forced {
        roles.push("forced-subtitle".to_string());
    }
    let adaptation = crate::tracks::text::TextAdaptation {
        id,
        lang: options.language.clone().unwrap_or_default(),
        roles,
        representations: vec![representation.clone()],
    };
    (representation, adaptation)
}

/// Fetch + parse the selected subtitle representation, push cues into
/// the video sink so the wgpu overlay can render them.
///
/// Two delivery patterns are supported:
///   1. Single-file VTT (the common "external .vtt per language"
///      pattern) — `single_file_url` set, segments empty. Download
///      whole file once, parse as raw WebVTT, hand off, done.
///   2. ISO BMFF VTT in CMAF — `segment_init` + `segments` populated.
///      Stream segments through the normal download path, parse each
///      as `vttc` boxes, push cues incrementally.
///
/// Both paths skip silently if the representation isn't decodable
/// (TTML for now).
/// `active` is the live cell holding the currently-selected subtitle
/// representation. If the consumer flips it (via clear_subtitle_track
/// or set_subtitle_track to a different track) the task notices between
/// operations and exits so stale downloads stop wasting bandwidth.
///
/// Only a real `Player::stop()` (a new `stop_epoch`) ends the task. It used
/// to share the player's per-pipeline stop signal, which every seek and
/// audio switch fires: a seek during the single-file download, or any seek
/// during CMAF streaming, ended the subtitles for good.
pub(super) async fn text_play<V: VideoSink>(
    text_representation: crate::tracks::text::TextRepresentation,
    stop_epoch: Arc<AtomicU64>,
    http: Arc<HttpClient>,
    video_sink: Arc<V>,
    active: Arc<StdMutex<Option<crate::tracks::text::TextRepresentation>>>,
    // the player's selection counter and the value it had for this run
    target: (Arc<AtomicU64>, u64),
    position_ms: Arc<AtomicU64>,
    // where manifest fonts are cached (`Player::set_font_cache_dir`)
    font_cache_dir: Option<std::path::PathBuf>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let epoch_at_start = stop_epoch.load(Ordering::SeqCst);
    let stopped = || stop_epoch.load(Ordering::SeqCst) != epoch_at_start;
    // Helper: did the consumer change subtitle selection out from under
    // us? Any newer selection counts, the same track picked again too.
    let target_id = text_representation.id;
    let still_selected = |active: &Arc<StdMutex<Option<crate::tracks::text::TextRepresentation>>>| -> bool {
        target.0.load(Ordering::SeqCst) == target.1
            && active.lock().unwrap().as_ref().is_some_and(|r| r.id == target_id)
    };

    // ---- host-supplied cues: already parsed, nothing to fetch ----
    if let Some(cues) = &text_representation.external_cues {
        if !still_selected(&active) {
            return Ok(());
        }
        log::info!(
            "[subs] external track {} selected: {} cues",
            text_representation.id,
            cues.len()
        );
        video_sink.queue_subtitle_cues(cues.as_ref().clone());
        return Ok(());
    }

    // ---- ASS/SSA: one script file per track ----
    if text_representation.is_ass() {
        let Some(url) = &text_representation.single_file_url else {
            return Err(SubtitleLoadError::other(
                "ASS track is not a single file (only BaseURL delivery is supported)".into(),
            ));
        };
        log::info!("[subs] downloading ASS script: {}", url);
        let bytes = match http.get(url.clone(), RequestKind::InitSegment).await {
            Ok(b) => b,
            Err(e) => return Err(SubtitleLoadError::fetch(&format!("script {url}"), e)),
        };
        if stopped() || !still_selected(&active) {
            return Ok(());
        }
        // Fonts the manifest lists for the track, before the first frame so
        // it doesn't flash up in the fallback face. Without an essential one
        // (DVB EssentialProperty) the track is not shown at all; a
        // supplemental one falls back to another face. Fetched in parallel
        // and through the host's font cache directory when one is set.
        let fetched = super::font_cache::fetch_fonts(&text_representation.fonts, &http, font_cache_dir).await;
        if stopped() || !still_selected(&active) {
            return Ok(());
        }
        for (font, res) in text_representation.fonts.iter().zip(fetched) {
            match res {
                Ok(bytes) => {
                    let faces = video_sink.add_subtitle_font(bytes);
                    log::info!("[subs] font {} ({:?}): {} faces", font.url, font.family, faces);
                }
                Err(e) if font.essential => {
                    return Err(SubtitleLoadError::fetch(&format!("essential font {}", font.url), e));
                }
                Err(e) => log::info!("[subs] font {} not loaded: {}", font.url, e),
            }
        }
        // Through the sidecar parser for its charset detection: `.ass`
        // files are not reliably UTF-8 either.
        match crate::parsers::sidecar::parse(&bytes, crate::parsers::sidecar::SubtitleFormat::Ass, None, 0) {
            Ok(parsed) => {
                if let Some(script) = &parsed.script {
                    log::info!(
                        "[subs] ASS script: {} events, {} styles, {}x{}, {} embedded fonts ({})",
                        script.events.len(),
                        script.styles.len() - 1,
                        script.play_res_x,
                        script.play_res_y,
                        script.fonts.len(),
                        parsed.encoding,
                    );
                }
                video_sink.queue_subtitle_cues(parsed.cues);
            }
            Err(e) => return Err(SubtitleLoadError::other(format!("script {url} not usable: {e}"))),
        }
        return Ok(());
    }

    if !text_representation.is_webvtt() {
        log::info!(
            "[subs] representation {} is not WebVTT ({}/{}) — skipping",
            text_representation.id,
            text_representation.codecs,
            text_representation.mime_type,
        );
        return Ok(());
    }

    // ---- single-file delivery ----
    if let Some(url) = &text_representation.single_file_url {
        log::info!("[subs] downloading single-file VTT: {}", url);
        let bytes = match http.get(url.clone(), RequestKind::InitSegment).await {
            Ok(b) => b,
            Err(e) => return Err(SubtitleLoadError::fetch(&format!("subtitle file {url}"), e)),
        };
        if stopped() || !still_selected(&active) {
            return Ok(());
        }
        let cues = crate::parsers::vtt::parse_segment(&bytes, 0);
        log::info!(
            "[subs] parsed {} cues from {} bytes (single VTT file); {}",
            cues.len(),
            bytes.len(),
            settings_summary(&cues)
        );
        // Diagnostic for "Czech (or any non-ASCII) renders wrong" reports:
        // if the source isn't UTF-8 (some Windows-1250 / ISO-8859-2 VTT
        // files exist in the wild despite the spec) we'd see U+FFFD
        // replacement chars in the text. If the source IS UTF-8 but the
        // consumer's font lacks Latin Extended-A glyphs, the text here
        // looks fine and the problem is the font. The byte preview lets
        // us tell which.
        if let Some(first) = cues.first() {
            let head = first.text.chars().take(80).collect::<String>();
            let raw_head: String = bytes
                .iter()
                .take(160)
                .map(|b| format!("{:02x}", b))
                .collect::<Vec<_>>()
                .join(" ");
            log::debug!(
                "[subs] first cue text {:?} (chars={}); raw bytes head: {}",
                head,
                first.text.chars().count(),
                raw_head
            );
        }
        if cues.is_empty() {
            // Dump a hex+ASCII preview of the first 256 bytes so future
            // "0 cues" reports show what we actually got — line endings,
            // BOM, or some upstream format we don't recognise yet.
            let preview_len = bytes.len().min(256);
            let mut hex_dump = String::new();
            let mut ascii_dump = String::new();
            for &b in &bytes[..preview_len] {
                hex_dump.push_str(&format!("{:02x} ", b));
                ascii_dump.push(if b.is_ascii_graphic() || b == b' ' {
                    b as char
                } else if b == b'\n' {
                    '↵'
                } else if b == b'\r' {
                    '⏎'
                } else {
                    '.'
                });
            }
            log::warn!(
                "[subs] no cues parsed — preview ({} bytes):\n  hex: {}\n  txt: {}",
                preview_len, hex_dump, ascii_dump
            );
        }
        video_sink.queue_subtitle_cues(cues);
        return Ok(());
    }

    // ---- ISO BMFF CMAF delivery ----
    let init = match &text_representation.segment_init {
        Some(s) => s,
        None => {
            log::info!(
                "[subs] representation {} has no segments and no single-file URL",
                text_representation.id
            );
            return Ok(());
        }
    };
    let _ = init.download(&http, RequestKind::InitSegment).await;

    // Segments are fetched in a window around the playhead: the one under it
    // first, then up to CMAF_LOOKAHEAD ahead. The whole title used to be
    // fetched back to back from the first segment at start (thousands of
    // requests on a film, competing with the video download). A seek, either
    // way, just moves the window; what was fetched stays queued.
    let segments = &text_representation.segments;
    let origin = segments.first().map(|s| s.start_time()).unwrap_or_default();
    let mut fetched = vec![false; segments.len()];
    let mut remaining = segments.len();
    while remaining > 0 {
        if stopped() || !still_selected(&active) {
            break;
        }
        let pos = Duration::from_millis(position_ms.load(Ordering::Relaxed));
        let Some(i) = next_text_segment(segments, &fetched, origin, pos, CMAF_LOOKAHEAD) else {
            crate::rt::sleep(Duration::from_millis(500)).await;
            continue;
        };
        fetched[i] = true;
        remaining -= 1;
        let seg = &segments[i];
        match seg.download(&http, RequestKind::Segment).await {
            Ok(d) => {
                let pts_ms = seg.start_time().as_millis() as i64;
                let cues = crate::parsers::vtt::parse_segment(&d.data, pts_ms);
                if !cues.is_empty() {
                    log::debug!("[subs] segment {} produced {} cues", i, cues.len());
                    video_sink.queue_subtitle_cues(cues);
                }
            }
            Err(e) => {
                log::warn!("[subs] segment {} download failed: {}", i, e);
            }
        }
    }
    Ok(())
}



/// How far past the playhead CMAF subtitle segments are fetched.
const CMAF_LOOKAHEAD: Duration = Duration::from_secs(60);

/// The text segment to fetch next: the unfetched one under the playhead,
/// else the first unfetched one starting within `lookahead` of it. Times are
/// relative to the first segment (the playhead is 0-based). `None` = nothing
/// due yet.
fn next_text_segment(
    segments: &[crate::tracks::segment::Segment],
    fetched: &[bool],
    origin: Duration,
    pos: Duration,
    lookahead: Duration,
) -> Option<usize> {
    let rel = |t: Duration| t.saturating_sub(origin);
    let horizon = pos + lookahead;
    (0..segments.len()).find(|&i| {
        !fetched[i] && rel(segments[i].end_time()) > pos && rel(segments[i].start_time()) <= horizon
    })
}

/// One line on the cue settings a track carries — the placement input the
/// renderer honours and the first thing to check when "our subtitles sit
/// higher/lower than player X" comes in: `line:`/`position:` in the file
/// override every default, in every player.
fn settings_summary(cues: &[crate::parsers::vtt::VttCue]) -> String {
    let with = cues.iter().filter(|c| !c.settings.is_empty()).count();
    if with == 0 {
        return "no cue settings (default placement)".to_string();
    }
    let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for c in cues {
        if !c.settings.is_empty() {
            *counts.entry(c.settings.as_str()).or_insert(0) += 1;
        }
    }
    let mut top: Vec<(&str, usize)> = counts.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let shown: Vec<String> = top.iter().take(3).map(|(s, n)| format!("{:?}×{}", s, n)).collect();
    format!("{} with settings, most common {}", with, shown.join(", "))
}

#[cfg(test)]
mod tests {
    use super::next_text_segment;
    use crate::tracks::segment::Segment;
    use std::time::Duration;

    fn segs(n: u64, secs: u64, origin_s: u64) -> Vec<Segment> {
        (0..n)
            .map(|i| {
                let (a, b) = ((origin_s + i * secs) * 1000, (origin_s + (i + 1) * secs) * 1000);
                Segment::new(&"http://x/".to_string(), &format!("{i}.m4s"), 0, 0, Some(a), Some(b), Some(1000)).unwrap()
            })
            .collect()
    }

    #[test]
    fn text_segments_follow_the_playhead_window() {
        // 100 segments of 6 s, presentation times starting at 3600 s.
        let s = segs(100, 6, 3600);
        let origin = s[0].start_time();
        let ahead = Duration::from_secs(60);
        let mut fetched = vec![false; s.len()];
        let next = |f: &[bool], pos_s: u64| next_text_segment(&s, f, origin, Duration::from_secs(pos_s), ahead);
        // Start at 0: segment 0 first, then only up to 60 s ahead (0..=10).
        for want in 0..=10 {
            assert_eq!(next(&fetched, 0), Some(want));
            fetched[want] = true;
        }
        assert_eq!(next(&fetched, 0), None);
        // Seek to 300 s: the segment under the playhead comes first.
        assert_eq!(next(&fetched, 300), Some(50));
        fetched[50] = true;
        assert_eq!(next(&fetched, 300), Some(51));
        // Seek back to 30 s: already fetched there, so only the window's tail.
        assert_eq!(next(&fetched, 30), Some(11));
    }
}

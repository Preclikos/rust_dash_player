use quick_xml::de::from_str;
use serde::Deserialize;

use crate::net::{HttpClient, RequestKind};

#[derive(Clone)]
pub struct Manifest {
    pub content: String,
    pub mpd: MPD,
}

impl Manifest {
    pub async fn new(
        url: String,
        http: &HttpClient,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let content = http
            .get_text(url, RequestKind::Manifest)
            .await
            .map_err(|e| -> Box<dyn std::error::Error> {
                format!("manifest download: {}", e).into()
            })?;
        Self::from_content(content)
    }

    /// Parse an already-downloaded MPD (see [`ManifestPrefetch`]).
    pub(crate) fn from_content(content: String) -> Result<Self, Box<dyn std::error::Error>> {
        let mpd = Self::parse(&content)?;
        Ok(Manifest { content, mpd })
    }

    fn parse(content: &str) -> Result<MPD, Box<dyn std::error::Error>> {
        let mut mpd = from_str::<MPD>(content).map_err(|e| -> Box<dyn std::error::Error> {
            log::error!("Failed to parse MPD: {}", e);
            "Failed to parse MPD".into()
        })?;
        mpd.normalize();
        Ok(mpd)
    }
}

/// A manifest download started before the [`Player`](crate::Player) exists.
///
/// Building the player means building its renderers (GPU device, shaders,
/// audio output) — ~120 ms on a Galaxy S21, more on TV SoCs and in the
/// browser — and a manifest GET issued by the player waits for all of it. A shell that
/// knows the URL starts this first, builds the player, then hands it over
/// with [`Player::adopt_manifest_prefetch`](crate::Player::adopt_manifest_prefetch):
/// the download overlaps the renderer set-up. Must be started inside the
/// player's runtime (it spawns on [`crate::rt`]).
pub struct ManifestPrefetch {
    pub(crate) url: String,
    /// Becomes the player's client on adoption: same interceptor, and its
    /// pool keeps the connection the manifest warmed.
    pub(crate) http: std::sync::Arc<HttpClient>,
    pub(crate) rx: tokio::sync::oneshot::Receiver<Result<String, String>>,
}

impl ManifestPrefetch {
    /// Start downloading `url` through `interceptor` (the one the player
    /// will use — a link-resolving / header-adding interceptor must see the
    /// manifest request as usual).
    pub fn start(
        url: impl Into<String>,
        interceptor: Option<std::sync::Arc<dyn crate::net::RequestInterceptor>>,
    ) -> Self {
        let url = url.into();
        let http = std::sync::Arc::new(HttpClient::new());
        if let Some(interceptor) = interceptor {
            http.set_interceptor(interceptor);
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (client, target) = (std::sync::Arc::clone(&http), url.clone());
        crate::rt::spawn(async move {
            let res = client
                .get_text(target, RequestKind::Manifest)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(res);
        });
        Self { url, http, rx }
    }
}

#[derive(Deserialize, Clone)]
pub struct MPD {
    #[serde(rename = "@mediaPresentationDuration")]
    pub media_presentation_duration: String,

    #[serde(rename = "Period")]
    pub periods: Vec<Period>,
}

impl MPD {
    /// After parsing: Representations take `mimeType` / `codecs` from their
    /// AdaptationSet when they don't set their own (DASH common
    /// attributes), and get their numeric key: `Representation@id` is a
    /// string in DASH, the player keys representations by number. A
    /// numeric id is its own number; any other id gets the next number no
    /// numeric id in the MPD uses.
    fn normalize(&mut self) {
        for a in self.periods.iter_mut().flat_map(|p| &mut p.adaptation_sets) {
            for r in &mut a.representations {
                if r.mime_type.is_empty() {
                    r.mime_type = a.mime_type.clone().unwrap_or_default();
                }
                if r.codecs.is_none() {
                    r.codecs = a.codecs.clone();
                }
            }
            if a.content_type.is_empty() {
                let mime = a.mime_type.clone().or_else(|| a.representations.first().map(|r| r.mime_type.clone())).unwrap_or_default();
                a.content_type = match mime.split('/').next().unwrap_or("") {
                    "video" => "video",
                    "audio" => "audio",
                    "text" => "text",
                    _ if mime.contains("ttml") || mime.contains("vtt") => "text",
                    _ => "",
                }
                .to_string();
            }
        }
        let reps = || self.periods.iter().flat_map(|p| &p.adaptation_sets).flat_map(|a| &a.representations);
        let mut next = reps().filter_map(|r| r.id_attr.parse::<u32>().ok()).max().map_or(0, |m| m.saturating_add(1));
        for r in self.periods.iter_mut().flat_map(|p| &mut p.adaptation_sets).flat_map(|a| &mut a.representations) {
            r.id = match r.id_attr.parse::<u32>() {
                Ok(n) => n,
                Err(_) => {
                    next = next.saturating_add(1);
                    next - 1
                }
            };
        }
    }
}

#[derive(Deserialize, Clone)]
pub struct Period {
    #[serde(rename = "AdaptationSet")]
    pub adaptation_sets: Vec<AdaptationSet>,
}

#[derive(Deserialize, Clone)]
pub struct AdaptationSet {
    #[serde(rename = "@id")]
    pub id: u32,
    /// From `mimeType` when absent (see `MPD::normalize`).
    #[serde(rename = "@contentType", default)]
    pub content_type: String,
    #[serde(rename = "@subsegmentAlignment")]
    pub subsegment_alignment: Option<bool>,

    #[serde(rename = "@maxWidth")]
    pub max_width: Option<u32>,
    #[serde(rename = "@maxHeight")]
    pub max_height: Option<u32>,
    #[serde(rename = "@frameRate")]
    pub frame_rate: Option<String>,
    #[serde(rename = "@par")]
    pub par: Option<String>,

    #[serde(rename = "@lang")]
    pub lang: Option<String>,

    /// Common to the Representations (see `MPD::normalize`).
    #[serde(rename = "@mimeType")]
    pub mime_type: Option<String>,
    #[serde(rename = "@codecs")]
    pub codecs: Option<String>,

    /// DASH `Role` element — `urn:mpeg:dash:role:2011` `value` attribute
    /// (e.g. "main", "dub", "commentary"). Multiple roles per track are
    /// allowed by the spec; we keep the lot.
    #[serde(rename = "Role", default)]
    pub roles: Vec<Property>,

    // NOTE: SupplementalProperty / EssentialProperty are deliberately NOT
    // parsed here. quick-xml's serde adapter requires repeating elements
    // (Vec<T>) to be CONTIGUOUS in the XML; real DASH manifests interleave
    // SupplementalProperty with ContentProtection / Role / Representation
    // and the parser blows up with "duplicate field SupplementalProperty".
    // HDR/DV detection therefore relies on a post-hoc raw-XML scan
    // (`manifest::extract_property_values`) at track-build time, not on
    // serde fields. See VideoRepresentation::is_hdr10 / is_dolby_vision.

    #[serde(rename = "Representation")]
    pub representations: Vec<Representation>,
}

/// DASH `SupplementalProperty` / `EssentialProperty` / `Role` element.
/// Identified by `schemeIdUri`; optional `value` carries the payload.
#[derive(Deserialize, Clone, Debug)]
pub struct Property {
    #[serde(rename = "@schemeIdUri")]
    pub scheme_id_uri: String,
    #[serde(rename = "@value")]
    pub value: Option<String>,
}

#[derive(Deserialize, Clone)]
pub struct Representation {
    /// `@id` as written (any string).
    #[serde(rename = "@id")]
    pub id_attr: String,
    /// The player's key for it (see `MPD::number_representations`).
    #[serde(skip)]
    pub id: u32,
    #[serde(rename = "@bandwidth")]
    pub bandwidth: u64,
    /// Inherited from the AdaptationSet when the Representation has none.
    #[serde(rename = "@mimeType", default)]
    pub mime_type: String,

    /// Inherited from the AdaptationSet when the Representation has none.
    #[serde(rename = "@codecs")]
    pub codecs: Option<String>,

    #[serde(rename = "@width")]
    pub width: Option<u32>,
    #[serde(rename = "@height")]
    pub height: Option<u32>,
    #[serde(rename = "@frameRate")]
    pub frame_rate: Option<String>,
    #[serde(rename = "@sar")]
    pub sar: Option<String>,

    #[serde(rename = "@audioSamplingRate")]
    pub audio_sampling_rate: Option<u32>,

    #[serde(rename = "@audioChannelConfiguration")]
    pub audio_channel_config: Option<String>,

    #[serde(rename = "BaseURL")]
    pub base_url: BaseURL,
    #[serde(rename = "SegmentBase")]
    pub segment_base: Option<SegmentBase>,

    // SupplementalProperty / EssentialProperty / AudioChannelConfiguration
    // at Representation level have the same interleaving problem as on
    // AdaptationSet. We pull them out of the raw XML in
    // `manifest::extract_property_values`.
}

#[derive(Deserialize, Clone)]
pub struct BaseURL {
    #[serde(rename = "$text")]
    pub value: String,
}

#[derive(Deserialize, Clone)]
pub struct SegmentBase {
    #[serde(rename = "@indexRange")]
    pub index_range: String,

    #[serde(rename = "Initialization")]
    pub initialization: Initialization,
}

#[derive(Deserialize, Clone)]
pub struct Initialization {
    #[serde(rename = "@range")]
    pub range: String,
}

// ---------------------------------------------------------------------------
// Raw-XML helpers — work around quick-xml's "duplicate field" error on
// interleaved repeating elements. We slice out the substring for a given
// AdaptationSet / Representation block from `Manifest::content` and walk
// it for the specific descriptors we care about. Light string search, no
// re-parse — we already validated structure via serde.
// ---------------------------------------------------------------------------

/// Slice the substring `<AdaptationSet id="adaptation_id" ...>...</AdaptationSet>`
/// out of the raw MPD content. Returns `None` if no AdaptationSet with
/// that id is found (e.g. content_type mismatch in caller's mental model).
pub fn slice_adaptation_set(content: &str, adaptation_id: u32) -> Option<&str> {
    let needle = format!("<AdaptationSet id=\"{}\"", adaptation_id);
    let start = content.find(&needle)?;
    let rest = &content[start..];
    let end = rest.find("</AdaptationSet>")?;
    Some(&rest[..end])
}

/// Slice the substring `<Representation id="rep_id" ...>...</Representation>`
/// out of the given block (typically the result of `slice_adaptation_set`).
pub fn slice_representation<'a>(block: &'a str, rep_id: &str) -> Option<&'a str> {
    let needle = format!("<Representation id=\"{}\"", rep_id);
    let start = block.find(&needle)?;
    let rest = &block[start..];
    let end = rest.find("</Representation>")?;
    Some(&rest[..end])
}

/// Find all `<SupplementalProperty|EssentialProperty>` elements in
/// `block` whose `schemeIdUri` contains `scheme_substring`. Returns the
/// `value` attribute of each match.
pub fn find_descriptor_values(block: &str, scheme_substring: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = block;
    while let Some(open) = cursor.find('<') {
        let after = &cursor[open + 1..];
        let tag_end = match after.find('>') {
            Some(i) => i,
            None => break,
        };
        let tag = &after[..tag_end];
        // We only care about *Property elements (Supplemental / Essential).
        let is_prop = tag.starts_with("SupplementalProperty")
            || tag.starts_with("EssentialProperty");
        if is_prop && tag.contains(scheme_substring) {
            // Pull out the value="..." attribute if present.
            if let Some(val_start) = tag.find("value=\"") {
                let rest = &tag[val_start + 7..];
                if let Some(val_end) = rest.find('"') {
                    out.push(rest[..val_end].to_string());
                }
            }
        }
        cursor = &after[tag_end + 1..];
    }
    out
}

/// A font a text track asks the player to download (DVB-DASH font
/// download descriptor, ETSI TS 103 285 §7.2.1.1):
///
/// ```xml
/// <SupplementalProperty schemeIdUri="urn:dvb:dash:fontdownload:2014" value="1"
///     dvb:url="fonts/OpenSans-SemiBold.ttf" dvb:fontFamily="Open Sans Semibold"
///     dvb:mimeType="application/font-sfnt"/>
/// ```
///
/// An `EssentialProperty` marks the font as required for the track; a
/// track may carry any number of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontDownload {
    pub url: String,
    pub family: Option<String>,
    pub mime_type: Option<String>,
    pub essential: bool,
}

/// Every DVB font download descriptor in `block`. Attributes are matched by
/// local name (`dvb:url`, or `url` under any prefix).
pub fn find_font_downloads(block: &str) -> Vec<FontDownload> {
    let attr = |tag: &str, name: &str| -> Option<String> {
        let mut rest = tag;
        while let Some(i) = rest.find(&format!("{name}=\"")) {
            let before = rest[..i].chars().last();
            let after = &rest[i + name.len() + 2..];
            if matches!(before, Some(':') | Some(' ') | Some('\n') | Some('\t') | Some('\r')) {
                return after.find('"').map(|e| after[..e].to_string());
            }
            rest = after;
        }
        None
    };
    let mut out = Vec::new();
    let mut cursor = block;
    while let Some(open) = cursor.find('<') {
        let after = &cursor[open + 1..];
        let Some(tag_end) = after.find('>') else { break };
        let tag = &after[..tag_end];
        let essential = tag.starts_with("EssentialProperty");
        if (essential || tag.starts_with("SupplementalProperty")) && tag.contains("urn:dvb:dash:fontdownload:2014") {
            if let Some(url) = attr(tag, "url") {
                out.push(FontDownload {
                    url,
                    family: attr(tag, "fontFamily"),
                    mime_type: attr(tag, "mimeType"),
                    essential,
                });
            }
        }
        cursor = &after[tag_end + 1..];
    }
    out
}

/// Parse the comma-separated `@value` of any
/// `<SupplementalProperty schemeIdUri="urn:mpeg:dash:adaptation-set-switching:2016" value="..."/>`
/// inside `block` and return the referenced AdaptationSet IDs.
///
/// Per ISO/IEC 23009-1 §5.8.5.6, this property declares the set of *other*
/// AdaptationSet ids that the containing set can be seamlessly switched
/// to/from. The relationship is meant to be symmetric: if A lists B, B
/// should list A. Callers should still treat the resulting graph as
/// undirected (be defensive against asymmetric manifests).
///
/// Multiple SupplementalProperty elements with this scheme are allowed and
/// are concatenated. Non-integer values are skipped silently.
pub fn find_switchable_ids(block: &str) -> Vec<u32> {
    let mut out = Vec::new();
    for raw_value in find_descriptor_values(block, "adaptation-set-switching:2016") {
        for piece in raw_value.split(',') {
            if let Ok(id) = piece.trim().parse::<u32>() {
                out.push(id);
            }
        }
    }
    out
}

/// Return the channel count of the FIRST usable `<AudioChannelConfiguration>`
/// in `block`, e.g. for parsing audio channel counts from a Representation.
///
/// The MPEG scheme (`urn:mpeg:dash:23003:3:audio_channel_configuration:2011`)
/// carries the count as a decimal. Dolby's schemes
/// (`tag:dolby.com,2014:dash:audio_channel_configuration:2011`,
/// `urn:dolby:dash:audio_channel_configuration:2011`), which (E-)AC-3 and
/// Atmos manifests use, carry a hex speaker mask instead (`F801` = 5.1) —
/// read as a decimal, `4000` (mono) would come out as 4000 channels.
pub fn find_audio_channel_count(block: &str) -> Option<u32> {
    let mut cursor = block;
    while let Some(open) = cursor.find("<AudioChannelConfiguration") {
        let after = &cursor[open..];
        let tag_end = after.find('>')?;
        let tag = &after[..tag_end];
        if let Some(val_start) = tag.find("value=\"") {
            let rest = &tag[val_start + 7..];
            if let Some(val_end) = rest.find('"') {
                let value = &rest[..val_end];
                let count = if tag.contains("dolby") {
                    dolby_channel_mask_count(value)
                } else {
                    value.parse::<u32>().ok()
                };
                if let Some(n) = count {
                    return Some(n);
                }
            }
        }
        cursor = &after[tag_end + 1..];
    }
    None
}

/// Channel count of a Dolby `audio_channel_configuration` value: the 16-bit
/// E-AC-3 `chanmap` (ETSI TS 102 366 Table E.1.4) as 4 hex digits, bit 0 =
/// MSB. Some bits stand for a speaker pair (Lc/Rc, Lrs/Rrs, Lsd/Rsd, Lw/Rw,
/// Vhl/Vhr, Lts/Rts) and count twice: `F801` = L C R Ls Rs LFE = 6,
/// `FA01` = + Lrs/Rrs = 8.
pub fn dolby_channel_mask_count(value: &str) -> Option<u32> {
    if value.len() != 4 {
        return None;
    }
    let mask = u16::from_str_radix(value, 16).ok()?;
    const PAIRS: [u32; 6] = [5, 6, 9, 10, 11, 13];
    let count = (0..16u32)
        .filter(|bit| mask & (0x8000 >> bit) != 0)
        .map(|bit| if PAIRS.contains(&bit) { 2 } else { 1 })
        .sum();
    (count > 0).then_some(count)
}

/// Whether `block` signals Dolby Atmos in E-AC-3 (Joint Object Coding):
/// `<SupplementalProperty schemeIdUri="tag:dolby.com,2018:dash:EC3_ExtensionType:2018" value="JOC"/>`.
pub fn signals_eac3_joc(block: &str) -> bool {
    find_descriptor_values(block, "EC3_ExtensionType")
        .iter()
        .any(|v| v.eq_ignore_ascii_case("JOC"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fragment of the user's real DASH manifest — kept tight enough to read
    /// at a glance but with all the elements the helpers below need to
    /// distinguish (two switching-equivalent video AdaptationSets, an audio
    /// adaptation with EC-3 channel config, multi-language text). When
    /// adding new helper tests, prefer extracting the slice from this
    /// fixture so they stay realistic.
    /// Compact-but-realistic DASH fragment. Carries enough of the
    /// elements the helpers below need to distinguish (two
    /// switching-equivalent video AdaptationSets, an audio adaptation
    /// with EC-3 channel config) so test failures point at real-world
    /// breakages, not synthetic edge cases.
    const REAL_MPD: &str = r#"<MPD mediaPresentationDuration="PT9382.375S">
<Period id="0">
<AdaptationSet id="223705" contentType="video" maxWidth="1920" maxHeight="1080">
<ContentProtection schemeIdUri="urn:uuid:1077efec-c0b2-4d02-ace3-3c1e52e2fb4b"/>
<Role schemeIdUri="urn:mpeg:dash:role:2011" value="main"/>
<Representation id="315074" bandwidth="6000000" codecs="hvc1.1.6.L120.90" mimeType="video/mp4" width="1920" height="1080"><BaseURL>seg-315074/</BaseURL><SegmentBase indexRange="1130-19929"><Initialization range="0-1129"/></SegmentBase></Representation>
<Representation id="315075" bandwidth="3000000" codecs="hvc1.1.6.L93.90" mimeType="video/mp4" width="1280" height="720"><BaseURL>seg-315075/</BaseURL><SegmentBase indexRange="1130-19929"><Initialization range="0-1129"/></SegmentBase></Representation>
<SupplementalProperty schemeIdUri="urn:mpeg:dash:adaptation-set-switching:2016" value="223714"/>
</AdaptationSet>
<AdaptationSet id="223707" contentType="audio" lang="en">
<Representation id="315079" bandwidth="768000" codecs="ec-3" mimeType="audio/mp4"><BaseURL>seg-315079/</BaseURL><AudioChannelConfiguration schemeIdUri="urn:mpeg:dash:23003:3:audio_channel_configuration:2011" value="6"/></Representation>
</AdaptationSet>
<AdaptationSet id="223714" contentType="video" maxWidth="3840" maxHeight="2160">
<ContentProtection schemeIdUri="urn:uuid:1077efec-c0b2-4d02-ace3-3c1e52e2fb4b"/>
<Role schemeIdUri="urn:mpeg:dash:role:2011" value="main"/>
<SupplementalProperty schemeIdUri="urn:mpeg:dash:colour_primaries" value="9"/>
<SupplementalProperty schemeIdUri="urn:mpeg:dash:TransferCharacteristics" value="16"/>
<Representation id="315086" bandwidth="14000000" codecs="hvc1.2.4.L150.90" mimeType="video/mp4" width="3840" height="2160"><BaseURL>seg-315086/</BaseURL><SegmentBase indexRange="1130-19929"><Initialization range="0-1129"/></SegmentBase></Representation>
<SupplementalProperty schemeIdUri="urn:mpeg:dash:adaptation-set-switching:2016" value="223705"/>
</AdaptationSet>
</Period>
</MPD>"#;

    // -------------------------------------------------------------------
    // slice_adaptation_set
    // -------------------------------------------------------------------

    #[test]
    fn slice_adaptation_set_returns_block_for_matching_id() {
        let block = slice_adaptation_set(REAL_MPD, 223705).expect("found");
        assert!(block.contains("contentType=\"video\""));
        assert!(block.contains("id=\"315074\""));
        assert!(block.contains("id=\"315075\""));
        // Must not bleed into the next AdaptationSet.
        assert!(!block.contains("id=\"315086\""));
        assert!(!block.contains("contentType=\"audio\""));
    }

    #[test]
    fn slice_adaptation_set_handles_second_video_set() {
        // 223714 sits AFTER an audio AdaptationSet — verifies the slicer
        // doesn't terminate at the first </AdaptationSet> after `start`.
        let block = slice_adaptation_set(REAL_MPD, 223714).expect("found");
        assert!(block.contains("maxWidth=\"3840\""));
        assert!(block.contains("id=\"315086\""));
        assert!(!block.contains("id=\"315074\""));
    }

    #[test]
    fn slice_adaptation_set_missing_id_returns_none() {
        assert!(slice_adaptation_set(REAL_MPD, 999_999).is_none());
    }

    #[test]
    fn slice_adaptation_set_prefix_id_doesnt_match() {
        // "22370" must NOT match adaptation id "223705" because the
        // needle ends with the closing `"` quote. Guards against future
        // refactors that drop the quote and accidentally let `22370`
        // match a longer id by prefix.
        assert!(slice_adaptation_set(REAL_MPD, 22370).is_none());
    }

    // -------------------------------------------------------------------
    // slice_representation
    // -------------------------------------------------------------------

    #[test]
    fn slice_representation_pulls_inner_rep_block() {
        let adapt = slice_adaptation_set(REAL_MPD, 223705).unwrap();
        let rep = slice_representation(adapt, "315074").expect("rep found");
        assert!(rep.contains("bandwidth=\"6000000\""));
        assert!(rep.contains("width=\"1920\""));
        assert!(!rep.contains("id=\"315075\""));
    }

    #[test]
    fn slice_representation_missing_id_returns_none() {
        let adapt = slice_adaptation_set(REAL_MPD, 223705).unwrap();
        assert!(slice_representation(adapt, "999").is_none());
    }

    // -------------------------------------------------------------------
    // find_descriptor_values
    // -------------------------------------------------------------------

    #[test]
    fn font_downloads_are_found_with_any_prefix_and_many_per_set() {
        let block = r#"<AdaptationSet id="9" contentType="text" mimeType="text/x-ssa">
            <SupplementalProperty schemeIdUri="urn:dvb:dash:fontdownload:2014" value="1"
                dvb:url="fonts/OpenSans-SemiBold.ttf" dvb:fontFamily="Open Sans Semibold" dvb:mimeType="application/font-sfnt"/>
            <EssentialProperty schemeIdUri="urn:dvb:dash:fontdownload:2014" value="1" x:url="https://cdn/x/Roboto-Medium.ttf"/>
            <SupplementalProperty schemeIdUri="urn:other" dvb:url="nope.ttf"/>
            <Representation id="1" bandwidth="1" mimeType="text/x-ssa"><BaseURL>cs.ass</BaseURL></Representation>"#;
        let f = find_font_downloads(block);
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].url, "fonts/OpenSans-SemiBold.ttf");
        assert_eq!(f[0].family.as_deref(), Some("Open Sans Semibold"));
        assert_eq!(f[0].mime_type.as_deref(), Some("application/font-sfnt"));
        assert!(!f[0].essential);
        assert_eq!(f[1].url, "https://cdn/x/Roboto-Medium.ttf");
        assert!(f[1].essential);
    }

    #[test]
    fn find_descriptor_values_finds_supplemental_property_values() {
        let adapt = slice_adaptation_set(REAL_MPD, 223714).unwrap();
        let primaries = find_descriptor_values(adapt, "colour_primaries");
        assert_eq!(primaries, vec!["9".to_string()]);
        let xfer = find_descriptor_values(adapt, "TransferCharacteristics");
        assert_eq!(xfer, vec!["16".to_string()]);
    }

    #[test]
    fn find_descriptor_values_returns_empty_when_scheme_absent() {
        let adapt = slice_adaptation_set(REAL_MPD, 223705).unwrap();
        // No Dolby Vision essentials in this fragment.
        let dv = find_descriptor_values(adapt, "dolby_vision");
        assert!(dv.is_empty());
    }

    #[test]
    fn find_descriptor_values_skips_non_property_elements_with_value_attr() {
        // ContentProtection has a value-ish-looking schemeIdUri but isn't
        // a *Property element, so it must NOT be returned.
        let adapt = slice_adaptation_set(REAL_MPD, 223705).unwrap();
        let cp = find_descriptor_values(adapt, "uuid:1077efec");
        assert!(cp.is_empty());
    }

    #[test]
    fn find_descriptor_values_can_find_multiple_matches() {
        // Sanity-check with a hand-rolled fragment containing two
        // SupplementalProperty elements with the same scheme.
        let frag = r#"<AdaptationSet>
            <SupplementalProperty schemeIdUri="urn:foo:bar" value="A"/>
            <SupplementalProperty schemeIdUri="urn:foo:bar" value="B"/>
            <SupplementalProperty schemeIdUri="urn:other" value="X"/>
        </AdaptationSet>"#;
        let vals = find_descriptor_values(frag, "foo:bar");
        assert_eq!(vals, vec!["A".to_string(), "B".to_string()]);
    }

    // -------------------------------------------------------------------
    // find_switchable_ids
    // -------------------------------------------------------------------

    #[test]
    fn find_switchable_ids_returns_single_id() {
        let adapt = slice_adaptation_set(REAL_MPD, 223705).unwrap();
        assert_eq!(find_switchable_ids(adapt), vec![223714]);
    }

    #[test]
    fn find_switchable_ids_handles_comma_separated_list() {
        let frag = r#"<AdaptationSet>
            <SupplementalProperty
                schemeIdUri="urn:mpeg:dash:adaptation-set-switching:2016"
                value="1, 2,3 , 4"/>
        </AdaptationSet>"#;
        // Whitespace around commas is tolerated.
        assert_eq!(find_switchable_ids(frag), vec![1, 2, 3, 4]);
    }

    #[test]
    fn find_switchable_ids_skips_non_integer_pieces() {
        let frag = r#"<AdaptationSet>
            <SupplementalProperty
                schemeIdUri="urn:mpeg:dash:adaptation-set-switching:2016"
                value="42,not-a-number,99"/>
        </AdaptationSet>"#;
        assert_eq!(find_switchable_ids(frag), vec![42, 99]);
    }

    #[test]
    fn find_switchable_ids_empty_when_property_absent() {
        let frag = r#"<AdaptationSet>
            <Role value="main"/>
        </AdaptationSet>"#;
        assert!(find_switchable_ids(frag).is_empty());
    }

    // -------------------------------------------------------------------
    // find_audio_channel_count
    // -------------------------------------------------------------------

    #[test]
    fn find_audio_channel_count_reads_value() {
        let audio_adapt = slice_adaptation_set(REAL_MPD, 223707).unwrap();
        assert_eq!(find_audio_channel_count(audio_adapt), Some(6));
    }

    #[test]
    fn find_audio_channel_count_none_when_absent() {
        let video_adapt = slice_adaptation_set(REAL_MPD, 223705).unwrap();
        // Video doesn't carry AudioChannelConfiguration.
        assert_eq!(find_audio_channel_count(video_adapt), None);
    }

    #[test]
    fn find_audio_channel_count_returns_first_match() {
        let frag = r#"<Representation>
            <AudioChannelConfiguration value="2"/>
            <AudioChannelConfiguration value="6"/>
        </Representation>"#;
        // Spec-wise we only expect one per Representation, but if there
        // are two the helper picks the first (consistent, predictable).
        assert_eq!(find_audio_channel_count(frag), Some(2));
    }

    #[test]
    fn find_audio_channel_count_reads_dolby_hex_mask() {
        let frag = r#"<Representation codecs="ec-3">
            <AudioChannelConfiguration schemeIdUri="tag:dolby.com,2014:dash:audio_channel_configuration:2011" value="F801"/>
        </Representation>"#;
        assert_eq!(find_audio_channel_count(frag), Some(6));
        let frag = r#"<AudioChannelConfiguration schemeIdUri="urn:dolby:dash:audio_channel_configuration:2011" value="4000"/>"#;
        assert_eq!(find_audio_channel_count(frag), Some(1));
    }

    #[test]
    fn dolby_channel_mask_counts_pairs_twice() {
        assert_eq!(dolby_channel_mask_count("4000"), Some(1)); // C
        assert_eq!(dolby_channel_mask_count("A000"), Some(2)); // L R
        assert_eq!(dolby_channel_mask_count("F801"), Some(6)); // 5.1
        assert_eq!(dolby_channel_mask_count("fa01"), Some(8)); // 7.1 (Lrs/Rrs pair)
        assert_eq!(dolby_channel_mask_count("0000"), None);
        assert_eq!(dolby_channel_mask_count("6"), None);
    }

    #[test]
    fn signals_eac3_joc_reads_dolby_extension_type() {
        let frag = r#"<AdaptationSet>
            <SupplementalProperty schemeIdUri="tag:dolby.com,2018:dash:EC3_ExtensionType:2018" value="JOC"/>
        </AdaptationSet>"#;
        assert!(signals_eac3_joc(frag));
        assert!(!signals_eac3_joc(REAL_MPD));
    }

    // -------------------------------------------------------------------
    // Manifest::parse — round-trip a small MPD through serde
    // -------------------------------------------------------------------

    #[test]
    fn parse_accepts_realistic_two_video_adaptation_mpd() {
        // Use from_str directly so any serde/quick-xml error surfaces in
        // the test output instead of being swallowed by Manifest::parse's
        // generic "Failed to parse MPD" wrap.
        let mpd: MPD = quick_xml::de::from_str(REAL_MPD)
            .unwrap_or_else(|e| panic!("MPD parse failed: {}\n--- input ---\n{}", e, REAL_MPD));
        assert_eq!(mpd.periods.len(), 1);
        let p = &mpd.periods[0];
        // Three AdaptationSets: video, audio, video.
        assert_eq!(p.adaptation_sets.len(), 3);
        let video_ids: Vec<u32> = p
            .adaptation_sets
            .iter()
            .filter(|a| a.content_type == "video")
            .map(|a| a.id)
            .collect();
        assert_eq!(video_ids, vec![223705, 223714]);
    }

    #[test]
    fn string_ids_and_adaptation_set_common_attributes() {
        let mpd = r#"<MPD mediaPresentationDuration="PT10S"><Period>
  <AdaptationSet id="0" contentType="video">
    <Representation id="7" bandwidth="1" mimeType="video/mp4"><BaseURL>a.mp4</BaseURL></Representation>
    <Representation id="video-hd" bandwidth="2" mimeType="video/mp4"><BaseURL>b.mp4</BaseURL></Representation>
  </AdaptationSet>
  <AdaptationSet id="1" mimeType="text/x-ssa" codecs="ass">
    <Representation id="sub-cs" bandwidth="1"><BaseURL>cs.ass</BaseURL></Representation>
  </AdaptationSet>
</Period></MPD>"#;
        let mpd = Manifest::parse(mpd).unwrap();
        assert_eq!(mpd.periods[0].adaptation_sets[1].content_type, "text");
        let sub = &mpd.periods[0].adaptation_sets[1].representations[0];
        assert_eq!((sub.mime_type.as_str(), sub.codecs.as_deref()), ("text/x-ssa", Some("ass")));
        let ids: Vec<(String, u32)> = mpd.periods[0]
            .adaptation_sets
            .iter()
            .flat_map(|a| &a.representations)
            .map(|r| (r.id_attr.clone(), r.id))
            .collect();
        assert_eq!(ids, vec![("7".into(), 7), ("video-hd".into(), 8), ("sub-cs".into(), 9)]);
    }

    #[test]
    fn parse_rejects_malformed_xml() {
        let bad = "<MPD><Period><AdaptationSet";
        assert!(Manifest::parse(bad).is_err());
    }
}

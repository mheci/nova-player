//! UI-free HLS master/media playlist parsing. Pure string work: no sockets, no GUI.
//!
//! `#EXT-X-STREAM-INF` variants and `#EXT-X-MEDIA` rendition URIs are resolved
//! against the master URL and kept in document order. `Debug` redacts credentials,
//! paths and query tokens so parsed playlists are safe to log.

use std::fmt;

pub const MAX_PLAYLIST_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_LINES: usize = 10_000;
pub const MAX_LINE_BYTES: usize = 8 * 1024;
pub const MAX_VARIANTS: usize = 512;
pub const MAX_RENDITIONS: usize = 512;
pub const MAX_URL_BYTES: usize = 16 * 1024;

const MAX_NUMBER: u64 = 1_000_000_000;
const MAX_DURATION: f64 = 86_400.0 * 30.0;
const MAX_VALUE_BYTES: usize = 1024;

/// `WIDTHxHEIGHT` from a `RESOLUTION` attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolution {
    pub width: u32,
    pub height: u32,
}

/// One playable `EXT-X-STREAM-INF` variant. `uri` is resolved against the master URL.
#[derive(Clone, PartialEq)]
pub struct Variant {
    pub uri: String,
    pub bandwidth: u64,
    pub average_bandwidth: Option<u64>,
    pub resolution: Option<Resolution>,
    pub codecs: Option<String>,
    pub frame_rate: Option<f64>,
    pub audio_group: Option<String>,
    pub subtitle_group: Option<String>,
}

impl Variant {
    /// Average bandwidth when present, peak bandwidth otherwise. Used for both
    /// bandwidth limits and the data-saver ranking.
    pub fn bandwidth_cost(&self) -> u64 {
        self.average_bandwidth.unwrap_or(self.bandwidth)
    }
}

impl fmt::Debug for Variant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Variant")
            .field("uri", &safe_display_url(&self.uri))
            .field("bandwidth", &self.bandwidth)
            .field("average_bandwidth", &self.average_bandwidth)
            .field("resolution", &self.resolution)
            .field("codecs", &self.codecs)
            .field("frame_rate", &self.frame_rate)
            .field("audio_group", &self.audio_group)
            .field("subtitle_group", &self.subtitle_group)
            .finish()
    }
}

/// An `EXT-X-I-FRAME-STREAM-INF` variant, used for seeking previews.
#[derive(Clone, PartialEq)]
pub struct IFrameVariant {
    pub uri: String,
    pub bandwidth: u64,
    pub average_bandwidth: Option<u64>,
    pub codecs: Option<String>,
    pub resolution: Option<Resolution>,
    pub video: Option<String>,
}

impl fmt::Debug for IFrameVariant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IFrameVariant")
            .field("uri", &safe_display_url(&self.uri))
            .field("bandwidth", &self.bandwidth)
            .field("average_bandwidth", &self.average_bandwidth)
            .field("codecs", &self.codecs)
            .field("resolution", &self.resolution)
            .field("video", &self.video)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenditionKind {
    Audio,
    Subtitles,
    Video,
    ClosedCaptions,
}

impl RenditionKind {
    fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "AUDIO" => Some(Self::Audio),
            "SUBTITLES" => Some(Self::Subtitles),
            "VIDEO" => Some(Self::Video),
            "CLOSED-CAPTIONS" => Some(Self::ClosedCaptions),
            _ => None,
        }
    }
}

/// One `EXT-X-MEDIA` rendition. `uri` is resolved when the attribute is present.
#[derive(Clone, PartialEq)]
pub struct MediaRendition {
    pub kind: RenditionKind,
    pub group_id: String,
    pub name: String,
    pub language: Option<String>,
    pub uri: Option<String>,
    pub default: bool,
    pub autoselect: bool,
    pub forced: bool,
    pub channels: Option<String>,
}

impl fmt::Debug for MediaRendition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaRendition")
            .field("kind", &self.kind)
            .field("group_id", &self.group_id)
            .field("name", &self.name)
            .field("language", &self.language)
            .field("uri", &self.uri.as_deref().map(safe_display_url))
            .field("default", &self.default)
            .field("autoselect", &self.autoselect)
            .field("forced", &self.forced)
            .field("channels", &self.channels)
            .finish()
    }
}

/// A parsed master playlist. All lists are in document order; callers pick a
/// variant with [`MasterPlaylist::choose_variant`].
#[derive(Clone)]
pub struct MasterPlaylist {
    pub base_url: String,
    pub variants: Vec<Variant>,
    pub i_frame_variants: Vec<IFrameVariant>,
    pub renditions: Vec<MediaRendition>,
}

impl fmt::Debug for MasterPlaylist {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MasterPlaylist")
            .field("base_url", &safe_display_url(&self.base_url))
            .field("variants", &self.variants)
            .field("i_frame_variants", &self.i_frame_variants)
            .field("renditions", &self.renditions)
            .finish()
    }
}

/// Limits used by [`MasterPlaylist::choose_variant`]. `None` means no constraint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SelectionPrefs {
    pub max_height: Option<u32>,
    pub max_bandwidth: Option<u64>,
    /// Pick the cheapest variant instead of the best quality.
    pub data_saver: bool,
}

impl MasterPlaylist {
    /// Best variant within the requested limits. Quality mode prefers the tallest
    /// resolution, then the highest average bandwidth; data-saver mode reverses
    /// the bandwidth preference. Equal candidates keep document order.
    pub fn choose_variant(&self, prefs: SelectionPrefs) -> Option<&Variant> {
        self.variants
            .iter()
            .enumerate()
            .filter(|(_, variant)| {
                prefs
                    .max_height
                    .is_none_or(|height| variant.resolution.is_none_or(|r| r.height <= height))
                    && prefs
                        .max_bandwidth
                        .is_none_or(|limit| variant.bandwidth_cost() <= limit)
            })
            .min_by(|(left_index, left), (right_index, right)| {
                let order = if prefs.data_saver {
                    left.bandwidth_cost()
                        .cmp(&right.bandwidth_cost())
                        .then_with(|| quality(left).cmp(&quality(right)))
                } else {
                    quality(right)
                        .cmp(&quality(left))
                        .then_with(|| right.bandwidth_cost().cmp(&left.bandwidth_cost()))
                };
                order.then_with(|| left_index.cmp(right_index))
            })
            .map(|(_, variant)| variant)
    }

    pub fn default_variant(&self) -> Option<&Variant> {
        self.choose_variant(SelectionPrefs::default())
    }

    /// Audio renditions ordered by group, then DEFAULT first, then name.
    pub fn audio_renditions(&self) -> Vec<&MediaRendition> {
        self.sorted_renditions(RenditionKind::Audio)
    }

    /// Subtitle renditions ordered by group, then DEFAULT first, then name.
    pub fn subtitle_renditions(&self) -> Vec<&MediaRendition> {
        self.sorted_renditions(RenditionKind::Subtitles)
    }

    fn sorted_renditions(&self, kind: RenditionKind) -> Vec<&MediaRendition> {
        let mut list: Vec<_> = self
            .renditions
            .iter()
            .filter(|rendition| rendition.kind == kind)
            .collect();
        list.sort_by(|left, right| {
            left.group_id
                .cmp(&right.group_id)
                .then_with(|| right.default.cmp(&left.default))
                .then_with(|| left.name.cmp(&right.name))
        });
        list
    }
}

fn quality(variant: &Variant) -> (u32, u32) {
    variant
        .resolution
        .map(|r| (r.height, r.width))
        .unwrap_or_default()
}

/// Read-only summary of a media playlist. No segment is fetched or validated.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaPlaylist {
    pub segment_count: usize,
    pub duration: f64,
    pub target_duration: Option<f64>,
    pub media_sequence: u64,
    pub endlist: bool,
}

/// Parse an HLS master playlist fetched from `base_url`. Bounds are enforced
/// before decoding; unknown tags/attributes and malformed entries are skipped.
pub fn parse_master(text: &str, base_url: &str) -> Result<MasterPlaylist, String> {
    validate_base_url(base_url)?;
    let lines = checked_lines(text)?;
    let base_url = base_url.trim();
    let mut variants = Vec::new();
    let mut i_frame_variants = Vec::new();
    let mut renditions = Vec::new();
    // A STREAM-INF's URI is on the next non-comment line.
    let mut pending: Option<Vec<(String, String)>> = None;

    for line in lines {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(attributes) = pending.take() {
            // A tag here means the STREAM-INF had no URI; drop it and handle the tag.
            if !line.starts_with('#') {
                if let Some(variant) = variant_from(&attributes, line, base_url) {
                    if variants.len() == MAX_VARIANTS {
                        return Err(format!("HLS master has more than {MAX_VARIANTS} variants"));
                    }
                    variants.push(variant);
                }
                continue;
            }
        }
        if let Some(attributes) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            if let Some(attributes) = parse_attributes(attributes) {
                pending = Some(attributes);
            }
        } else if let Some(attributes) = line.strip_prefix("#EXT-X-MEDIA:") {
            if let Some(attributes) = parse_attributes(attributes) {
                if let Some(rendition) = rendition_from(&attributes, base_url) {
                    if renditions.len() == MAX_RENDITIONS {
                        return Err(format!(
                            "HLS master has more than {MAX_RENDITIONS} renditions"
                        ));
                    }
                    renditions.push(rendition);
                }
            }
        } else if let Some(attributes) = line.strip_prefix("#EXT-X-I-FRAME-STREAM-INF:") {
            if let Some(attributes) = parse_attributes(attributes) {
                if let Some(variant) = i_frame_from(&attributes, base_url) {
                    if i_frame_variants.len() == MAX_VARIANTS {
                        return Err(format!("HLS master has more than {MAX_VARIANTS} variants"));
                    }
                    i_frame_variants.push(variant);
                }
            }
        }
        // Unknown tags, comments and stray URIs are ignored.
    }

    if variants.is_empty() {
        return Err("not an HLS master playlist: no variants".into());
    }
    Ok(MasterPlaylist {
        base_url: base_url.to_owned(),
        variants,
        i_frame_variants,
        renditions,
    })
}

/// Summarize a media playlist without fetching segments. Unknown tags are ignored.
pub fn parse_media_playlist(text: &str) -> Result<MediaPlaylist, String> {
    let lines = checked_lines(text)?;
    let mut summary = MediaPlaylist {
        segment_count: 0,
        duration: 0.0,
        target_duration: None,
        media_sequence: 0,
        endlist: false,
    };
    let mut pending_duration = 0.0;

    for line in lines {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            if let Some(value) = line.strip_prefix("#EXTINF:") {
                pending_duration = value
                    .split_once(',')
                    .map(|(duration, _)| duration)
                    .unwrap_or(value)
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|duration| duration.is_finite() && *duration >= 0.0)
                    .unwrap_or(0.0);
            } else if let Some(value) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
                summary.target_duration = parse_duration(value);
            } else if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
                summary.media_sequence = value.trim().parse::<u64>().unwrap_or(0);
            } else if line == "#EXT-X-ENDLIST" {
                summary.endlist = true;
            }
            continue;
        }
        summary.segment_count += 1;
        summary.duration += pending_duration;
        if !summary.duration.is_finite() || summary.duration > MAX_DURATION {
            return Err("HLS media playlist duration is out of bounds".into());
        }
        pending_duration = 0.0;
    }
    Ok(summary)
}

/// Redact a URL for logs/UI: scheme, host and port only, never userinfo, path,
/// query tokens or fragments. Malformed URLs do not echo their input either.
pub fn safe_display_url(url: &str) -> String {
    let Some((scheme, rest)) = url.trim().split_once("://") else {
        return "<redacted hls url>".into();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    let has_suffix = rest[authority_end..]
        .chars()
        .any(|ch| ch == '?' || ch == '#');
    format!(
        "{scheme}://{host}/…{}",
        if has_suffix { "?<redacted>" } else { "" }
    )
}

fn checked_lines(text: &str) -> Result<Vec<&str>, String> {
    if text.len() > MAX_PLAYLIST_BYTES {
        return Err(format!(
            "HLS playlist is larger than {MAX_PLAYLIST_BYTES} bytes"
        ));
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<_> = text.lines().collect();
    if lines.len() > MAX_LINES {
        return Err(format!("HLS playlist has more than {MAX_LINES} lines"));
    }
    if let Some(line) = lines.iter().find(|line| line.len() > MAX_LINE_BYTES) {
        return Err(format!(
            "HLS playlist line is longer than {MAX_LINE_BYTES} bytes (len {})",
            line.len()
        ));
    }
    if !lines
        .first()
        .is_some_and(|line| line.trim_start().starts_with("#EXTM3U"))
    {
        return Err("not an HLS playlist: missing #EXTM3U".into());
    }
    Ok(lines)
}

fn variant_from(attributes: &[(String, String)], uri: &str, base_url: &str) -> Option<Variant> {
    let bandwidth = parse_number(attr(attributes, "BANDWIDTH")?)?;
    let uri = resolve_uri(base_url, uri).ok()?;
    Some(Variant {
        uri,
        bandwidth,
        average_bandwidth: attr(attributes, "AVERAGE-BANDWIDTH").and_then(parse_number),
        resolution: attr(attributes, "RESOLUTION").and_then(parse_resolution),
        codecs: attr(attributes, "CODECS").map(owned_clip),
        frame_rate: attr(attributes, "FRAME-RATE").and_then(parse_frame_rate),
        audio_group: attr(attributes, "AUDIO").map(owned_clip),
        subtitle_group: attr(attributes, "SUBTITLES").map(owned_clip),
    })
}

fn i_frame_from(attributes: &[(String, String)], base_url: &str) -> Option<IFrameVariant> {
    let uri = resolve_uri(base_url, attr(attributes, "URI")?).ok()?;
    let bandwidth = parse_number(attr(attributes, "BANDWIDTH")?)?;
    Some(IFrameVariant {
        uri,
        bandwidth,
        average_bandwidth: attr(attributes, "AVERAGE-BANDWIDTH").and_then(parse_number),
        codecs: attr(attributes, "CODECS").map(owned_clip),
        resolution: attr(attributes, "RESOLUTION").and_then(parse_resolution),
        video: attr(attributes, "VIDEO").map(owned_clip),
    })
}

fn rendition_from(attributes: &[(String, String)], base_url: &str) -> Option<MediaRendition> {
    let kind = RenditionKind::parse(attr(attributes, "TYPE")?)?;
    let group_id = clip(attr(attributes, "GROUP-ID")?);
    let name = clip(attr(attributes, "NAME")?);
    if group_id.is_empty() || name.is_empty() {
        return None;
    }
    // CLOSED-CAPTIONS renditions carry no URI; a stray one is ignored.
    let uri = if kind == RenditionKind::ClosedCaptions {
        None
    } else {
        attr(attributes, "URI").and_then(|uri| resolve_uri(base_url, uri).ok())
    };
    Some(MediaRendition {
        kind,
        group_id: group_id.to_owned(),
        name: name.to_owned(),
        language: attr(attributes, "LANGUAGE").map(owned_clip),
        uri,
        default: flag(attributes, "DEFAULT"),
        autoselect: flag(attributes, "AUTOSELECT"),
        forced: flag(attributes, "FORCED"),
        channels: attr(attributes, "CHANNELS").map(owned_clip),
    })
}

fn attr<'a>(attributes: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attributes
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

fn flag(attributes: &[(String, String)], key: &str) -> bool {
    attr(attributes, key).is_some_and(|value| value.eq_ignore_ascii_case("YES"))
}

fn parse_number(value: &str) -> Option<u64> {
    let number = value.trim().parse::<u64>().ok()?;
    (number > 0 && number <= MAX_NUMBER).then_some(number)
}

fn parse_duration(value: &str) -> Option<f64> {
    let duration = value.trim().parse::<f64>().ok()?;
    (duration.is_finite() && duration > 0.0 && duration <= MAX_DURATION).then_some(duration)
}

fn parse_frame_rate(value: &str) -> Option<f64> {
    let rate = value.trim().parse::<f64>().ok()?;
    (rate.is_finite() && rate > 0.0 && rate <= 1000.0).then_some(rate)
}

fn parse_resolution(value: &str) -> Option<Resolution> {
    let (width, height) = value.split_once('x')?;
    let width = width.trim().parse::<u32>().ok()?;
    let height = height.trim().parse::<u32>().ok()?;
    (width > 0 && height > 0 && width <= 100_000 && height <= 100_000)
        .then_some(Resolution { width, height })
}

fn clip(value: &str) -> &str {
    if value.len() <= MAX_VALUE_BYTES {
        return value;
    }
    let mut end = MAX_VALUE_BYTES;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn owned_clip(value: &str) -> String {
    clip(value).to_owned()
}

/// Parse an HLS attribute list: `KEY=value,KEY="quoted,value"`. On any syntax
/// error (unbalanced quotes, bad escapes, duplicate keys) the whole list is
/// rejected so no half-parsed entry is used.
fn parse_attributes(text: &str) -> Option<Vec<(String, String)>> {
    let bytes = text.as_bytes();
    let mut attributes = Vec::new();
    let mut index = 0;

    while index < bytes.len() {
        while index < bytes.len() && (bytes[index].is_ascii_whitespace() || bytes[index] == b',') {
            index += 1;
        }
        if index == bytes.len() {
            break;
        }
        let start = index;
        while index < bytes.len() && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'-')
        {
            index += 1;
        }
        if index == start {
            return None;
        }
        let key = text[start..index].to_ascii_uppercase();
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if bytes.get(index) != Some(&b'=') {
            return None;
        }
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }

        let value = if bytes.get(index) == Some(&b'"') {
            index += 1;
            let value_start = index;
            let mut closed = false;
            while index < bytes.len() {
                match bytes[index] {
                    b'"' => {
                        closed = true;
                        index += 1;
                        break;
                    }
                    b'\\' => {
                        let next = *bytes.get(index + 1)?;
                        if next != b'"' && next != b'\\' {
                            return None;
                        }
                        index += 2;
                    }
                    _ => index += 1,
                }
            }
            if !closed {
                return None;
            }
            let raw = &text[value_start..index - 1];
            raw.replace("\\\"", "\"").replace("\\\\", "\\")
        } else {
            let value_start = index;
            while index < bytes.len() && bytes[index] != b',' {
                index += 1;
            }
            let value = text[value_start..index].trim();
            if value.is_empty() {
                return None;
            }
            value.to_owned()
        };

        if attributes.iter().any(|(name, _)| name == &key) {
            return None;
        }
        attributes.push((key, value));
    }
    Some(attributes)
}

fn validate_base_url(base_url: &str) -> Result<(), String> {
    let url = base_url.trim();
    if !valid_uri_text(url) {
        return Err("invalid HLS base URL".into());
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err("HLS base URL must be an absolute http(s) URL".into());
    };
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        || rest.is_empty()
        || rest.starts_with('/')
        || rest.split(['/', '?', '#']).next().is_none_or(str::is_empty)
    {
        return Err("HLS base URL must be an absolute http(s) URL".into());
    }
    Ok(())
}

fn validate_reference(reference: &str) -> Result<(), String> {
    let url = reference.trim();
    if !valid_uri_text(url) {
        return Err("invalid HLS URI".into());
    }
    if url.starts_with("//") {
        return Ok(());
    }
    let prefix_end = url.find(['/', '?', '#']).unwrap_or(url.len());
    if let Some(colon) = url[..prefix_end].find(':') {
        let scheme = &url[..colon];
        let tail = &url[colon + 1..];
        if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
            || !tail.starts_with("//")
        {
            return Err("unsupported HLS URI scheme".into());
        }
    }
    Ok(())
}

fn valid_uri_text(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_URL_BYTES
        && !value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\' || ch == '"')
        && valid_percent_encoding(value)
}

fn valid_percent_encoding(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit()
            {
                return false;
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    true
}

/// Resolve a variant/rendition reference against the master URL. Absolute
/// http(s) references stay verbatim; other references are joined and normalized.
fn resolve_uri(base_url: &str, reference: &str) -> Result<String, String> {
    validate_reference(reference)?;
    let reference = reference.trim();
    if reference.starts_with("//") {
        let (scheme, _) = base_url.split_once("://").ok_or("invalid HLS base URL")?;
        return Ok(format!("{scheme}:{reference}"));
    }
    let prefix_end = reference.find(['/', '?', '#']).unwrap_or(reference.len());
    if reference[..prefix_end].contains(':') {
        return Ok(reference.to_owned());
    }

    let (scheme, rest) = base_url.split_once("://").ok_or("invalid HLS base URL")?;
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let base_path = if authority_end < rest.len() {
        &rest[authority_end..]
    } else {
        ""
    };
    let base_path = base_path.split(['?', '#']).next().unwrap_or(base_path);
    let base_dir = base_path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");

    let suffix_at = reference.find(['?', '#']).unwrap_or(reference.len());
    let (path_ref, suffix) = reference.split_at(suffix_at);
    let mut segments: Vec<&str> = if path_ref.starts_with('/') {
        Vec::new()
    } else {
        base_dir
            .split('/')
            .filter(|part| !part.is_empty())
            .collect()
    };
    for segment in path_ref.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let mut path = format!("/{}", segments.join("/"));
    if path_ref.ends_with('/') && !path.ends_with('/') {
        path.push('/');
    }
    Ok(format!("{scheme}://{authority}{path}{suffix}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://example.test/hls/master.m3u8";

    #[test]
    fn master_parses_variants_renditions_and_iframe() {
        let text = r#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aac",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English CC",LANGUAGE="en",DEFAULT=NO,FORCED=YES,URI="subs/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1500000,AVERAGE-BANDWIDTH=1200000,RESOLUTION=1280x720,CODECS="avc1.64001f,mp4a.40.2",FRAME-RATE=29.970,AUDIO="aac",SUBTITLES="subs"
video/720.m3u8
#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=200000,AVERAGE-BANDWIDTH=150000,RESOLUTION=1280x720,CODECS="avc1.64001f",URI="iframes/720.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=500000,RESOLUTION=640x360
video/360.m3u8
"#;
        let master = parse_master(text, BASE).unwrap();
        assert_eq!(master.base_url, BASE);
        assert_eq!(master.variants.len(), 2);

        let high = &master.variants[0];
        assert_eq!(high.uri, "https://example.test/hls/video/720.m3u8");
        assert_eq!(high.bandwidth, 1_500_000);
        assert_eq!(high.average_bandwidth, Some(1_200_000));
        assert_eq!(
            high.resolution,
            Some(Resolution {
                width: 1280,
                height: 720
            })
        );
        assert_eq!(high.codecs.as_deref(), Some("avc1.64001f,mp4a.40.2"));
        assert_eq!(high.frame_rate, Some(29.970));
        assert_eq!(high.audio_group.as_deref(), Some("aac"));
        assert_eq!(high.subtitle_group.as_deref(), Some("subs"));
        assert_eq!(high.bandwidth_cost(), 1_200_000);
        assert_eq!(master.variants[1].resolution.unwrap().height, 360);

        assert_eq!(master.i_frame_variants.len(), 1);
        let iframe = &master.i_frame_variants[0];
        assert_eq!(iframe.uri, "https://example.test/hls/iframes/720.m3u8");
        assert_eq!(iframe.bandwidth, 200_000);
        assert_eq!(iframe.average_bandwidth, Some(150_000));
        assert_eq!(iframe.video, None);

        assert_eq!(master.renditions.len(), 2);
        let audio = &master.renditions[0];
        assert_eq!(audio.kind, RenditionKind::Audio);
        assert_eq!(audio.group_id, "aac");
        assert_eq!(audio.name, "English");
        assert_eq!(audio.language.as_deref(), Some("en"));
        assert_eq!(
            audio.uri.as_deref(),
            Some("https://example.test/hls/audio/en.m3u8")
        );
        assert!(audio.default && audio.autoselect && !audio.forced);
        let subtitles = &master.renditions[1];
        assert_eq!(subtitles.kind, RenditionKind::Subtitles);
        assert_eq!(subtitles.group_id, "subs");
        assert!(subtitles.forced && !subtitles.default);
    }

    #[test]
    fn relative_absolute_and_protocol_relative_uris_resolve() {
        let text = r#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=100
video.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=200
../other/x.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=300
/cdn/root.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=400
//cdn.test/live.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=500
https://cdn.test/abs.m3u8?token=a%2Fb
"#;
        let master = parse_master(text, "https://example.test/hls/master.m3u8?sig=1").unwrap();
        let uris: Vec<_> = master
            .variants
            .iter()
            .map(|variant| variant.uri.as_str())
            .collect();
        assert_eq!(
            uris,
            [
                "https://example.test/hls/video.m3u8",
                "https://example.test/other/x.m3u8",
                "https://example.test/cdn/root.m3u8",
                "https://cdn.test/live.m3u8",
                "https://cdn.test/abs.m3u8?token=a%2Fb",
            ]
        );
    }

    #[test]
    fn malformed_lines_and_attributes_are_skipped() {
        let text = r#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=oops
bad-bandwidth.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=100,CODECS="unterminated
bad-quote.m3u8
#EXT-X-STREAM-INF:RESOLUTION=640x360
no-bandwidth.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=100
javascript:alert(1)
#EXT-X-STREAM-INF:BANDWIDTH=100
data:text/plain,bad
#EXT-X-STREAM-INF:BANDWIDTH=100,RESOLUTION=bogus
bad-res.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=100,BANDWIDTH=200
duplicate.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=100
https://example.test/ok.m3u8
"#;
        let master = parse_master(text, BASE).unwrap();
        let uris: Vec<_> = master
            .variants
            .iter()
            .map(|variant| variant.uri.as_str())
            .collect();
        assert_eq!(
            uris,
            [
                "https://example.test/hls/bad-res.m3u8",
                "https://example.test/ok.m3u8"
            ]
        );
        assert_eq!(master.variants[0].resolution, None);
    }

    #[test]
    fn unknown_tags_and_attributes_are_ignored() {
        let text = r#"#EXTM3U
#EXT-X-VERSION:4
#EXT-X-UNKNOWN-TAG:something,odd="value"
# a comment
#EXT-X-STREAM-INF:BANDWIDTH=100,CUSTOM="x,y",FRAME-RATE=24
ok.m3u8
"#;
        let master = parse_master(text, BASE).unwrap();
        assert_eq!(master.variants.len(), 1);
        assert_eq!(master.variants[0].frame_rate, Some(24.0));
        assert_eq!(master.variants[0].uri, "https://example.test/hls/ok.m3u8");
    }

    #[test]
    fn variant_selection_honors_limits_data_saver_and_stable_order() {
        let text = r#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1920x1080
high.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720
mid.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=854x480
low.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=400000,RESOLUTION=640x360
cheap.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720
mid-duplicate.m3u8
"#;
        let master = parse_master(text, BASE).unwrap();
        let pick = |prefs| {
            master
                .choose_variant(prefs)
                .map(|variant| variant.uri.as_str())
        };
        assert_eq!(
            pick(SelectionPrefs::default()),
            Some("https://example.test/hls/high.m3u8")
        );
        assert_eq!(
            master.default_variant().unwrap().uri,
            "https://example.test/hls/high.m3u8"
        );
        assert_eq!(
            pick(SelectionPrefs {
                max_height: Some(720),
                ..SelectionPrefs::default()
            }),
            Some("https://example.test/hls/mid.m3u8")
        );
        assert_eq!(
            pick(SelectionPrefs {
                max_bandwidth: Some(900_000),
                ..SelectionPrefs::default()
            }),
            Some("https://example.test/hls/low.m3u8")
        );
        assert_eq!(
            pick(SelectionPrefs {
                data_saver: true,
                ..SelectionPrefs::default()
            }),
            Some("https://example.test/hls/cheap.m3u8")
        );
        assert_eq!(
            pick(SelectionPrefs {
                max_height: Some(100),
                ..SelectionPrefs::default()
            }),
            None
        );
        assert_eq!(
            pick(SelectionPrefs {
                max_bandwidth: Some(100_000),
                ..SelectionPrefs::default()
            }),
            None
        );
    }

    #[test]
    fn rendition_lists_are_stable_and_default_first() {
        let text = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="b",NAME="Zulu",URI="z.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="s",NAME="French",LANGUAGE="fr"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="Stereo",DEFAULT=YES,URI="stereo.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="English",DEFAULT=NO,URI="en.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="Stereo",DEFAULT=YES,URI="stereo2.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="s",NAME="English",DEFAULT=YES
#EXT-X-STREAM-INF:BANDWIDTH=100
video.m3u8
"#;
        let master = parse_master(text, BASE).unwrap();
        let audio: Vec<_> = master
            .audio_renditions()
            .iter()
            .map(|rendition| (rendition.group_id.as_str(), rendition.name.as_str()))
            .collect();
        assert_eq!(
            audio,
            [
                ("a", "Stereo"),
                ("a", "Stereo"),
                ("a", "English"),
                ("b", "Zulu")
            ]
        );
        // Equal keys keep document order.
        let stereos: Vec<_> = master
            .audio_renditions()
            .iter()
            .filter(|rendition| rendition.group_id == "a" && rendition.default)
            .map(|rendition| rendition.uri.as_deref())
            .collect();
        assert_eq!(
            stereos,
            [
                Some("https://example.test/hls/stereo.m3u8"),
                Some("https://example.test/hls/stereo2.m3u8")
            ]
        );
        let subs: Vec<_> = master
            .subtitle_renditions()
            .iter()
            .map(|rendition| rendition.name.as_str())
            .collect();
        assert_eq!(subs, ["English", "French"]);
    }

    #[test]
    fn media_playlist_is_summarized_without_fetching() {
        let text = r#"#EXTM3U
#EXT-X-TARGETDURATION:6
#EXT-X-MEDIA-SEQUENCE:100
#EXTINF:6.0,
seg1.ts
#EXT-X-DISCONTINUITY
#EXTINF:5.5,title
seg2.ts
#EXT-X-UNKNOWN-TAG:x
#EXT-X-ENDLIST
"#;
        let playlist = parse_media_playlist(text).unwrap();
        assert_eq!(playlist.segment_count, 2);
        assert_eq!(playlist.duration, 11.5);
        assert_eq!(playlist.target_duration, Some(6.0));
        assert_eq!(playlist.media_sequence, 100);
        assert!(playlist.endlist);

        let live = "#EXTM3U\n#EXTINF:4,\na.ts\n";
        let playlist = parse_media_playlist(live).unwrap();
        assert_eq!(playlist.segment_count, 1);
        assert_eq!(playlist.duration, 4.0);
        assert!(!playlist.endlist);
        assert_eq!(playlist.target_duration, None);
    }

    #[test]
    fn bounds_are_enforced() {
        let too_big = "a".repeat(MAX_PLAYLIST_BYTES + 1);
        assert!(parse_master(&too_big, BASE).is_err());
        assert!(parse_media_playlist(&too_big).is_err());

        let too_many_lines = format!("#EXTM3U\n{}", "#EXT-X-UNKNOWN:x\n".repeat(MAX_LINES));
        assert!(parse_master(&too_many_lines, BASE).is_err());

        let long_line = format!(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100,{}\n",
            "A".repeat(MAX_LINE_BYTES)
        );
        assert!(parse_master(&long_line, BASE).is_err());

        let master = format!(
            "#EXTM3U\n{}",
            "#EXT-X-STREAM-INF:BANDWIDTH=100\nseg.m3u8\n".repeat(MAX_VARIANTS + 1)
        );
        assert!(parse_master(&master, BASE).is_err());
    }

    #[test]
    fn urls_are_redacted_in_debug() {
        let base = "https://alice:s3cr3t@example.test:8443/hls/master.m3u8?token=abc123";
        let text = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aac",NAME="English",URI="audio/en.m3u8?sig=private"
#EXT-X-STREAM-INF:BANDWIDTH=100,URI="ignored"
video.m3u8?sig=secret
#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=50,URI="iframes/x.m3u8?sig=hidden"
"#;
        let master = parse_master(text, base).unwrap();
        let debug = format!("{master:?}");
        for secret in [
            "alice",
            "s3cr3t",
            "abc123",
            "secret",
            "private",
            "hidden",
            "master.m3u8",
        ] {
            assert!(!debug.contains(secret), "debug leaked {secret:?}: {debug}");
        }
        assert!(debug.contains("https://example.test:8443/…?<redacted>"));
        assert_eq!(
            safe_display_url("HTTPS://bob:pw@cdn.test/a/b.m3u8?k=v"),
            "HTTPS://cdn.test/…?<redacted>"
        );
        assert_eq!(safe_display_url("not a url"), "<redacted hls url>");
    }

    #[test]
    fn headers_and_base_urls_are_validated() {
        assert!(parse_master(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100\na.m3u8\n",
            "javascript:alert(1)"
        )
        .is_err());
        assert!(parse_master(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100\na.m3u8\n",
            "data:text/plain,x"
        )
        .is_err());
        assert!(parse_master(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100\na.m3u8\n",
            "/relative/master.m3u8"
        )
        .is_err());
        assert!(parse_master("#EXT-X-STREAM-INF:BANDWIDTH=100\na.m3u8\n", BASE).is_err());
        assert!(parse_media_playlist("not a playlist").is_err());
    }
}

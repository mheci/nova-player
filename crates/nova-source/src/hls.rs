//! Pure-Rust HLS (`.m3u8`, RFC 8216) playlist parser and segmented byte source.
//!
//! Supports:
//! - Master playlists (`#EXT-X-STREAM-INF`: bandwidth, average bandwidth,
//!   resolution, frame rate, codecs, audio/subtitle groups, variant selection).
//! - Media playlists (`#EXTINF`, `#EXT-X-TARGETDURATION`,
//!   `#EXT-X-MEDIA-SEQUENCE`, `#EXT-X-BYTERANGE`, `#EXT-X-MAP`,
//!   `#EXT-X-PLAYLIST-TYPE`, `#EXT-X-DISCONTINUITY`, `#EXT-X-ENDLIST` VOD vs
//!   live).
//! - Safe relative URL resolution and strict redaction (`scheme://host` only)
//!   in `Debug`, `Display`, logs, and errors.

use crate::error::SourceError;
use crate::http::{build_agent, header, is_redirect, parse_url, resolve_redirect};
use crate::redact::redact_url;
use crate::{ByteSource, HttpConfig, HttpRangeSource, HTTP_MAX_REDIRECTS, MAX_READ};
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use url::Url;

/// Maximum playlist body accepted over HTTP or passed to [`parse_playlist`].
pub const MAX_HLS_PLAYLIST_BYTES: usize = 2 * 1024 * 1024;

/// Maximum number of variants accepted in one master playlist.
pub const MAX_HLS_VARIANTS: usize = 256;

/// Maximum number of segments accepted in one media playlist.
pub const MAX_HLS_SEGMENTS: usize = 100_000;

/// Maximum number of opened segment [`HttpRangeSource`] handles cached at once.
const MAX_CACHED_SEGMENT_SOURCES: usize = 16;

/// Maximum number of VOD segments probed eagerly at open time.
const DEFAULT_EAGER_PROBE_LIMIT: usize = 64;

/// Configuration for [`HlsSegmentSource`].
#[derive(Clone, Debug)]
pub struct HlsConfig {
    /// HTTP timeouts and read cap shared with playlist and segment requests.
    pub http: HttpConfig,
    /// Optional bandwidth ceiling (bits/sec) when selecting a master variant.
    pub max_bandwidth: Option<u64>,
    /// Optional vertical resolution ceiling (pixels) when selecting a master
    /// variant.
    pub max_height: Option<u32>,
    /// Maximum playlist payload size in bytes (clamped to
    /// [`MAX_HLS_PLAYLIST_BYTES`]).
    pub max_playlist_bytes: usize,
    /// Probe VOD segment lengths up front when segment count does not exceed
    /// this cap so `ByteSource::len` is known immediately.
    pub eager_probe_segment_limit: usize,
}

impl Default for HlsConfig {
    fn default() -> Self {
        Self {
            http: HttpConfig::default(),
            max_bandwidth: None,
            max_height: None,
            max_playlist_bytes: MAX_HLS_PLAYLIST_BYTES,
            eager_probe_segment_limit: DEFAULT_EAGER_PROBE_LIMIT,
        }
    }
}

/// Playlist type declared by `#EXT-X-PLAYLIST-TYPE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HlsPlaylistType {
    Vod,
    Event,
}

/// Byte sub-range declared by `#EXT-X-BYTERANGE` or `#EXT-X-MAP:BYTERANGE=...`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HlsByteRange {
    pub offset: u64,
    pub length: u64,
}

/// Initialization segment declared by `#EXT-X-MAP` (typically an fMP4 init
/// segment).
#[derive(Clone, PartialEq, Eq)]
pub struct HlsInitSegment {
    pub uri: String,
    pub byte_range: Option<HlsByteRange>,
}

impl fmt::Debug for HlsInitSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HlsInitSegment")
            .field("uri", &redact_uri_for_log(&self.uri))
            .field("byte_range", &self.byte_range)
            .finish()
    }
}

/// One variant stream entry from an HLS master playlist (`#EXT-X-STREAM-INF`).
#[derive(Clone, PartialEq)]
pub struct HlsVariant {
    pub bandwidth: u64,
    pub average_bandwidth: Option<u64>,
    pub resolution: Option<(u32, u32)>,
    pub frame_rate: Option<f64>,
    pub codecs: Option<String>,
    pub audio_group: Option<String>,
    pub subtitles_group: Option<String>,
    pub uri: String,
}

impl HlsVariant {
    /// Redacted `scheme://host` (or `<redacted-url>` for relative URIs).
    pub fn redacted_uri(&self) -> String {
        redact_uri_for_log(&self.uri)
    }
}

impl fmt::Debug for HlsVariant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HlsVariant")
            .field("bandwidth", &self.bandwidth)
            .field("average_bandwidth", &self.average_bandwidth)
            .field("resolution", &self.resolution)
            .field("frame_rate", &self.frame_rate)
            .field("codecs", &self.codecs)
            .field("audio_group", &self.audio_group)
            .field("subtitles_group", &self.subtitles_group)
            .field("uri", &redact_uri_for_log(&self.uri))
            .finish()
    }
}

/// Parsed HLS master playlist containing variant streams.
#[derive(Clone, Debug, PartialEq)]
pub struct HlsMasterPlaylist {
    pub version: Option<u32>,
    pub variants: Vec<HlsVariant>,
}

impl HlsMasterPlaylist {
    /// Select the highest-quality variant that fits within `max_bandwidth`
    /// (bits/sec). If all variants exceed `max_bandwidth`, falls back to the
    /// lowest-bandwidth variant so playback can still start.
    pub fn select_best_variant(&self, max_bandwidth: Option<u64>) -> Option<&HlsVariant> {
        select_best_variant_capped(&self.variants, max_bandwidth, None)
    }

    /// Select the highest-quality variant fitting within optional bandwidth and
    /// vertical resolution ceilings.
    pub fn select_best_variant_capped(
        &self,
        max_bandwidth: Option<u64>,
        max_height: Option<u32>,
    ) -> Option<&HlsVariant> {
        select_best_variant_capped(&self.variants, max_bandwidth, max_height)
    }
}

/// Standalone variant selector matching [`HlsMasterPlaylist::select_best_variant`].
pub fn select_best_variant(
    variants: &[HlsVariant],
    max_bandwidth: Option<u64>,
) -> Option<&HlsVariant> {
    select_best_variant_capped(variants, max_bandwidth, None)
}

/// Standalone variant selector with both bandwidth and vertical height caps.
pub fn select_best_variant_capped(
    variants: &[HlsVariant],
    max_bandwidth: Option<u64>,
    max_height: Option<u32>,
) -> Option<&HlsVariant> {
    if variants.is_empty() {
        return None;
    }
    let score = |v: &HlsVariant| -> (u64, u64, u64) {
        let pixels = v
            .resolution
            .map(|(w, h)| u64::from(w).saturating_mul(u64::from(h)))
            .unwrap_or(0);
        let avg = v.average_bandwidth.unwrap_or(v.bandwidth);
        (v.bandwidth, pixels, avg)
    };
    let within_caps = |v: &HlsVariant| -> bool {
        let bw_ok = max_bandwidth.is_none_or(|cap| v.bandwidth <= cap);
        let height_ok =
            max_height.is_none_or(|cap| v.resolution.is_none_or(|(_, height)| height <= cap));
        bw_ok && height_ok
    };

    variants
        .iter()
        .filter(|v| within_caps(v))
        .max_by_key(|v| score(v))
        .or_else(|| variants.iter().min_by_key(|v| score(v)))
}

/// One media segment entry in an HLS media playlist.
#[derive(Clone, PartialEq)]
pub struct HlsSegment {
    pub sequence: u64,
    pub duration: f64,
    pub title: Option<String>,
    pub uri: String,
    pub byte_range: Option<HlsByteRange>,
    pub map: Option<HlsInitSegment>,
    pub discontinuity: bool,
}

impl HlsSegment {
    /// Redacted `scheme://host` (or `<redacted-url>` for relative URIs).
    pub fn redacted_uri(&self) -> String {
        redact_uri_for_log(&self.uri)
    }
}

impl fmt::Debug for HlsSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HlsSegment")
            .field("sequence", &self.sequence)
            .field("duration", &self.duration)
            .field("title", &self.title)
            .field("uri", &redact_uri_for_log(&self.uri))
            .field("byte_range", &self.byte_range)
            .field("map", &self.map)
            .field("discontinuity", &self.discontinuity)
            .finish()
    }
}

/// Parsed HLS media playlist containing ordered media segments.
#[derive(Clone, Debug, PartialEq)]
pub struct HlsMediaPlaylist {
    pub version: Option<u32>,
    pub target_duration: u64,
    pub media_sequence: u64,
    pub end_list: bool,
    pub playlist_type: Option<HlsPlaylistType>,
    pub segments: Vec<HlsSegment>,
}

impl HlsMediaPlaylist {
    /// True when `#EXT-X-ENDLIST` is absent (live / sliding-window stream).
    pub fn is_live(&self) -> bool {
        !self.end_list
    }

    /// True when `#EXT-X-ENDLIST` is present (complete VOD stream).
    pub fn is_vod(&self) -> bool {
        self.end_list
    }

    /// Sum of declared `#EXTINF` segment durations in seconds.
    pub fn total_duration(&self) -> f64 {
        self.segments
            .iter()
            .map(|s| s.duration)
            .filter(|d| d.is_finite() && *d >= 0.0)
            .sum()
    }
}

/// Result of parsing an HLS `.m3u8` document.
#[derive(Clone, Debug, PartialEq)]
pub enum HlsPlaylist {
    Master(HlsMasterPlaylist),
    Media(HlsMediaPlaylist),
}

/// Parse an HLS `.m3u8` playlist (master or media).
///
/// When `base_url` is `Some`, every variant, segment, and `#EXT-X-MAP` URI is
/// resolved against it using the same security checks as [`HttpRangeSource`]
/// (only `http`/`https`, no `https`->`http` downgrade, no userinfo, no control
/// characters or whitespace).
pub fn parse_playlist(input: &str, base_url: Option<&str>) -> Result<HlsPlaylist, SourceError> {
    if input.len() > MAX_HLS_PLAYLIST_BYTES {
        return Err(SourceError::PlaylistTooLarge {
            max: MAX_HLS_PLAYLIST_BYTES,
        });
    }
    let parsed_base = match base_url {
        Some(base) => Some(parse_url(base)?),
        None => None,
    };

    let stripped = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut lines = stripped.lines().map(str::trim).filter(|l| !l.is_empty());

    let Some(first) = lines.next() else {
        return Err(SourceError::InvalidPlaylist("empty playlist"));
    };
    if first != "#EXTM3U" {
        return Err(SourceError::InvalidPlaylist("missing #EXTM3U header"));
    }

    let mut version: Option<u32> = None;
    let mut target_duration: Option<u64> = None;
    let mut media_sequence: u64 = 0;
    let mut end_list = false;
    let mut playlist_type: Option<HlsPlaylistType> = None;

    let mut variants: Vec<HlsVariant> = Vec::new();
    let mut segments: Vec<HlsSegment> = Vec::new();

    let mut pending_stream_inf: Option<StreamInf> = None;
    let mut pending_extinf: Option<(f64, Option<String>)> = None;
    let mut pending_byterange: Option<RawByteRange> = None;
    let mut active_map: Option<HlsInitSegment> = None;
    let mut pending_discontinuity = false;

    let mut saw_master_tag = false;
    let mut saw_media_tag = false;

    for line in lines {
        if let Some(tag_rest) = line.strip_prefix("#EXT-X-VERSION:") {
            let v = tag_rest
                .trim()
                .parse::<u32>()
                .map_err(|_| SourceError::InvalidPlaylist("invalid version"))?;
            version = Some(v);
            continue;
        }
        if let Some(tag_rest) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            saw_media_tag = true;
            let secs = tag_rest
                .trim()
                .parse::<u64>()
                .map_err(|_| SourceError::InvalidPlaylist("invalid target duration"))?;
            target_duration = Some(secs);
            continue;
        }
        if let Some(tag_rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            saw_media_tag = true;
            media_sequence = tag_rest
                .trim()
                .parse::<u64>()
                .map_err(|_| SourceError::InvalidPlaylist("invalid media sequence"))?;
            continue;
        }
        if let Some(tag_rest) = line.strip_prefix("#EXT-X-PLAYLIST-TYPE:") {
            saw_media_tag = true;
            playlist_type = match tag_rest.trim() {
                "VOD" => Some(HlsPlaylistType::Vod),
                "EVENT" => Some(HlsPlaylistType::Event),
                _ => return Err(SourceError::InvalidPlaylist("invalid playlist type")),
            };
            continue;
        }
        if line == "#EXT-X-ENDLIST" {
            saw_media_tag = true;
            end_list = true;
            continue;
        }
        if line == "#EXT-X-DISCONTINUITY" {
            saw_media_tag = true;
            pending_discontinuity = true;
            continue;
        }
        if let Some(attrs_raw) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            saw_master_tag = true;
            pending_stream_inf = Some(parse_stream_inf(attrs_raw)?);
            continue;
        }
        if let Some(extinf_raw) = line.strip_prefix("#EXTINF:") {
            saw_media_tag = true;
            pending_extinf = Some(parse_extinf(extinf_raw)?);
            continue;
        }
        if let Some(br_raw) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            saw_media_tag = true;
            pending_byterange = Some(parse_byterange(br_raw)?);
            continue;
        }
        if let Some(map_raw) = line.strip_prefix("#EXT-X-MAP:") {
            saw_media_tag = true;
            active_map = Some(parse_map(map_raw, parsed_base.as_ref())?);
            continue;
        }
        if line.starts_with('#') {
            // Other comment or unrecognized extension tag (RFC 8216: ignore unknown tags).
            continue;
        }

        // URI line: attach to pending #EXT-X-STREAM-INF or #EXTINF.
        if let Some(inf) = pending_stream_inf.take() {
            if variants.len() >= MAX_HLS_VARIANTS {
                return Err(SourceError::InvalidPlaylist("too many variants"));
            }
            let uri = resolve_playlist_uri(parsed_base.as_ref(), line)?;
            variants.push(HlsVariant {
                bandwidth: inf.bandwidth,
                average_bandwidth: inf.average_bandwidth,
                resolution: inf.resolution,
                frame_rate: inf.frame_rate,
                codecs: inf.codecs,
                audio_group: inf.audio_group,
                subtitles_group: inf.subtitles_group,
                uri,
            });
            continue;
        }

        if let Some((duration, title)) = pending_extinf.take() {
            if segments.len() >= MAX_HLS_SEGMENTS {
                return Err(SourceError::InvalidPlaylist("too many segments"));
            }
            let uri = resolve_playlist_uri(parsed_base.as_ref(), line)?;
            let byte_range = match pending_byterange.take() {
                Some(RawByteRange {
                    length,
                    offset: Some(offset),
                }) => Some(HlsByteRange { offset, length }),
                Some(RawByteRange {
                    length,
                    offset: None,
                }) => {
                    let prev = segments
                        .last()
                        .filter(|seg| seg.uri == uri)
                        .and_then(|seg| seg.byte_range)
                        .ok_or(SourceError::InvalidPlaylist("missing byterange offset"))?;
                    let offset = prev
                        .offset
                        .checked_add(prev.length)
                        .ok_or(SourceError::OffsetOverflow)?;
                    Some(HlsByteRange { offset, length })
                }
                None => None,
            };
            let sequence = media_sequence
                .checked_add(segments.len() as u64)
                .ok_or(SourceError::OffsetOverflow)?;
            segments.push(HlsSegment {
                sequence,
                duration,
                title,
                uri,
                byte_range,
                map: active_map.clone(),
                discontinuity: std::mem::take(&mut pending_discontinuity),
            });
            continue;
        }

        return Err(SourceError::InvalidPlaylist("unexpected uri without tag"));
    }

    if saw_master_tag && saw_media_tag {
        return Err(SourceError::InvalidPlaylist("mixed master and media tags"));
    }
    if pending_stream_inf.is_some() {
        return Err(SourceError::InvalidPlaylist(
            "dangling #EXT-X-STREAM-INF without uri",
        ));
    }
    if pending_extinf.is_some() {
        return Err(SourceError::InvalidPlaylist("dangling #EXTINF without uri"));
    }

    if saw_master_tag {
        if variants.is_empty() {
            return Err(SourceError::InvalidPlaylist(
                "master playlist has no variants",
            ));
        }
        return Ok(HlsPlaylist::Master(HlsMasterPlaylist { version, variants }));
    }

    if saw_media_tag {
        return Ok(HlsPlaylist::Media(HlsMediaPlaylist {
            version,
            target_duration: target_duration.unwrap_or(0),
            media_sequence,
            end_list,
            playlist_type,
            segments,
        }));
    }

    Err(SourceError::InvalidPlaylist("playlist contains no entries"))
}

struct StreamInf {
    bandwidth: u64,
    average_bandwidth: Option<u64>,
    resolution: Option<(u32, u32)>,
    frame_rate: Option<f64>,
    codecs: Option<String>,
    audio_group: Option<String>,
    subtitles_group: Option<String>,
}

struct RawByteRange {
    length: u64,
    offset: Option<u64>,
}

fn parse_stream_inf(raw: &str) -> Result<StreamInf, SourceError> {
    let attrs = parse_attribute_list(raw)?;
    let mut bandwidth: Option<u64> = None;
    let mut average_bandwidth: Option<u64> = None;
    let mut resolution: Option<(u32, u32)> = None;
    let mut frame_rate: Option<f64> = None;
    let mut codecs: Option<String> = None;
    let mut audio_group: Option<String> = None;
    let mut subtitles_group: Option<String> = None;

    for (key, value) in attrs {
        match key.as_str() {
            "BANDWIDTH" => {
                bandwidth = Some(
                    value
                        .parse::<u64>()
                        .map_err(|_| SourceError::InvalidPlaylist("invalid bandwidth"))?,
                );
            }
            "AVERAGE-BANDWIDTH" => {
                average_bandwidth = Some(
                    value
                        .parse::<u64>()
                        .map_err(|_| SourceError::InvalidPlaylist("invalid average bandwidth"))?,
                );
            }
            "RESOLUTION" => {
                let (w, h) = value
                    .split_once('x')
                    .or_else(|| value.split_once('X'))
                    .ok_or(SourceError::InvalidPlaylist("invalid resolution"))?;
                let width = w
                    .parse::<u32>()
                    .map_err(|_| SourceError::InvalidPlaylist("invalid resolution width"))?;
                let height = h
                    .parse::<u32>()
                    .map_err(|_| SourceError::InvalidPlaylist("invalid resolution height"))?;
                resolution = Some((width, height));
            }
            "FRAME-RATE" => {
                let fps = value
                    .parse::<f64>()
                    .map_err(|_| SourceError::InvalidPlaylist("invalid frame rate"))?;
                if !fps.is_finite() || fps <= 0.0 {
                    return Err(SourceError::InvalidPlaylist("invalid frame rate"));
                }
                frame_rate = Some(fps);
            }
            "CODECS" => codecs = Some(value),
            "AUDIO" => audio_group = Some(value),
            "SUBTITLES" => subtitles_group = Some(value),
            _ => {}
        }
    }

    let bandwidth = bandwidth.ok_or(SourceError::InvalidPlaylist("missing BANDWIDTH"))?;
    Ok(StreamInf {
        bandwidth,
        average_bandwidth,
        resolution,
        frame_rate,
        codecs,
        audio_group,
        subtitles_group,
    })
}

fn parse_extinf(raw: &str) -> Result<(f64, Option<String>), SourceError> {
    let (dur_str, title_part) = match raw.split_once(',') {
        Some((d, t)) => (d.trim(), Some(t.trim())),
        None => (raw.trim(), None),
    };
    let duration = dur_str
        .parse::<f64>()
        .map_err(|_| SourceError::InvalidPlaylist("invalid extinf duration"))?;
    if !duration.is_finite() || duration < 0.0 {
        return Err(SourceError::InvalidPlaylist("invalid extinf duration"));
    }
    let title = title_part.filter(|t| !t.is_empty()).map(str::to_owned);
    Ok((duration, title))
}

fn parse_byterange(raw: &str) -> Result<RawByteRange, SourceError> {
    let trimmed = raw.trim().trim_matches('"');
    let (len_str, offset_str) = match trimmed.split_once('@') {
        Some((l, o)) => (l.trim(), Some(o.trim())),
        None => (trimmed, None),
    };
    let length = len_str
        .parse::<u64>()
        .map_err(|_| SourceError::InvalidPlaylist("invalid byterange length"))?;
    if length == 0 {
        return Err(SourceError::InvalidPlaylist("zero byterange length"));
    }
    let offset = match offset_str {
        Some(o) => Some(
            o.parse::<u64>()
                .map_err(|_| SourceError::InvalidPlaylist("invalid byterange offset"))?,
        ),
        None => None,
    };
    Ok(RawByteRange { length, offset })
}

fn parse_map(raw: &str, base: Option<&Url>) -> Result<HlsInitSegment, SourceError> {
    let attrs = parse_attribute_list(raw)?;
    let mut uri: Option<String> = None;
    let mut byte_range: Option<HlsByteRange> = None;
    for (key, value) in attrs {
        match key.as_str() {
            "URI" => {
                uri = Some(resolve_playlist_uri(base, &value)?);
            }
            "BYTERANGE" => {
                let raw_br = parse_byterange(&value)?;
                byte_range = Some(HlsByteRange {
                    offset: raw_br.offset.unwrap_or(0),
                    length: raw_br.length,
                });
            }
            _ => {}
        }
    }
    let uri = uri.ok_or(SourceError::InvalidPlaylist("missing #EXT-X-MAP URI"))?;
    Ok(HlsInitSegment { uri, byte_range })
}

fn parse_attribute_list(raw: &str) -> Result<Vec<(String, String)>, SourceError> {
    let bytes = raw.as_bytes();
    let mut pos = 0usize;
    let mut out = Vec::new();
    while pos < bytes.len() {
        while pos < bytes.len() && (bytes[pos] == b' ' || bytes[pos] == b',' || bytes[pos] == b'\t')
        {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let key_start = pos;
        while pos < bytes.len() && bytes[pos] != b'=' {
            pos += 1;
        }
        if pos >= bytes.len() {
            return Err(SourceError::InvalidPlaylist("malformed attribute list"));
        }
        let key = raw[key_start..pos].trim().to_ascii_uppercase();
        pos += 1; // skip '='
        if key.is_empty() || pos >= bytes.len() {
            return Err(SourceError::InvalidPlaylist("malformed attribute value"));
        }
        let value = if bytes[pos] == b'"' {
            pos += 1;
            let val_start = pos;
            while pos < bytes.len() && bytes[pos] != b'"' {
                pos += 1;
            }
            if pos >= bytes.len() {
                return Err(SourceError::InvalidPlaylist(
                    "unterminated quoted attribute",
                ));
            }
            let val = raw[val_start..pos].to_owned();
            pos += 1; // skip closing '"'
            val
        } else {
            let val_start = pos;
            while pos < bytes.len() && bytes[pos] != b',' {
                pos += 1;
            }
            raw[val_start..pos].trim().to_owned()
        };
        out.push((key, value));
    }
    Ok(out)
}

fn resolve_playlist_uri(base: Option<&Url>, raw: &str) -> Result<String, SourceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(SourceError::InvalidUrl);
    }
    if let Some(base_url) = base {
        let resolved = resolve_redirect(base_url, trimmed)?;
        return Ok(resolved.into());
    }
    // No base URL supplied: if absolute URL, validate scheme/userinfo; if relative,
    // reject userinfo-like authority prefixes (`//user@host/...`).
    if trimmed.contains("://") {
        let parsed = parse_url(trimmed)?;
        return Ok(parsed.into());
    }
    if let Some(rest) = trimmed.strip_prefix("//") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if authority.is_empty() || authority.contains('@') {
            return Err(SourceError::InvalidUrl);
        }
    }
    Ok(trimmed.to_owned())
}

fn redact_uri_for_log(uri: &str) -> String {
    if uri.contains("://") {
        redact_url(uri)
    } else {
        "<redacted-url>".to_owned()
    }
}

/// Pluggable segment opener used by [`HlsSegmentSource`].
///
/// Production code uses the built-in HTTP range fetcher; tests can supply an
/// in-memory fetcher without opening sockets.
pub trait HlsSegmentFetcher: Send + Sync {
    /// Open a seekable [`ByteSource`] for the segment at `uri`.
    fn open_segment(&self, uri: &str) -> Result<Arc<dyn ByteSource>, SourceError>;

    /// Cancel in-flight segment work.
    fn cancel(&self) {}
}

struct HttpSegmentFetcher {
    http: HttpConfig,
    cache: Mutex<SegmentSourceCache>,
    cancelled: AtomicBool,
}

struct SegmentSourceCache {
    order: VecDeque<String>,
    map: HashMap<String, Arc<dyn ByteSource>>,
}

impl HttpSegmentFetcher {
    fn new(http: HttpConfig) -> Self {
        Self {
            http,
            cache: Mutex::new(SegmentSourceCache {
                order: VecDeque::new(),
                map: HashMap::new(),
            }),
            cancelled: AtomicBool::new(false),
        }
    }
}

impl HlsSegmentFetcher for HttpSegmentFetcher {
    fn open_segment(&self, uri: &str) -> Result<Arc<dyn ByteSource>, SourceError> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(SourceError::Cancelled);
        }
        {
            let cache = self.cache.lock().map_err(|_| SourceError::Poisoned)?;
            if let Some(existing) = cache.map.get(uri) {
                return Ok(Arc::clone(existing));
            }
        }
        let opened: Arc<dyn ByteSource> =
            Arc::new(HttpRangeSource::open_with_config(uri, self.http.clone())?);
        if self.cancelled.load(Ordering::SeqCst) {
            opened.cancel();
            return Err(SourceError::Cancelled);
        }
        let mut cache = self.cache.lock().map_err(|_| SourceError::Poisoned)?;
        if !cache.map.contains_key(uri) {
            while cache.order.len() >= MAX_CACHED_SEGMENT_SOURCES {
                if let Some(oldest) = cache.order.pop_front() {
                    cache.map.remove(&oldest);
                }
            }
            cache.order.push_back(uri.to_owned());
            cache.map.insert(uri.to_owned(), Arc::clone(&opened));
        }
        Ok(opened)
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Ok(cache) = self.cache.lock() {
            for source in cache.map.values() {
                source.cancel();
            }
        }
    }
}

#[derive(Clone)]
struct SegmentSlot {
    uri: String,
    byte_range: Option<HlsByteRange>,
    /// Start offset in the concatenated virtual byte stream (when known).
    logical_start: Option<u64>,
    /// Byte length of this slot (when known).
    length: Option<u64>,
}

struct SegmentLayout {
    slots: Vec<SegmentSlot>,
    /// Number of leading slots whose `logical_start` and `length` are resolved.
    resolved_count: usize,
    /// Cumulative byte length of `slots[..resolved_count]`.
    resolved_bytes: u64,
    /// Exact total byte length once all VOD slots are resolved.
    total_len: Option<u64>,
}

impl SegmentLayout {
    fn from_playlist(playlist: &HlsMediaPlaylist) -> Result<Self, SourceError> {
        let mut slots = Vec::with_capacity(playlist.segments.len() + 1);
        let mut last_map: Option<HlsInitSegment> = None;

        for seg in &playlist.segments {
            if let Some(map) = &seg.map {
                if last_map.as_ref() != Some(map) {
                    slots.push(SegmentSlot {
                        uri: map.uri.clone(),
                        byte_range: map.byte_range,
                        logical_start: None,
                        length: map.byte_range.map(|br| br.length),
                    });
                    last_map = Some(map.clone());
                }
            }
            slots.push(SegmentSlot {
                uri: seg.uri.clone(),
                byte_range: seg.byte_range,
                logical_start: None,
                length: seg.byte_range.map(|br| br.length),
            });
        }

        let mut resolved_count = 0usize;
        let mut resolved_bytes = 0u64;
        for slot in &mut slots {
            if let Some(len) = slot.length {
                slot.logical_start = Some(resolved_bytes);
                resolved_bytes = resolved_bytes
                    .checked_add(len)
                    .ok_or(SourceError::OffsetOverflow)?;
                resolved_count += 1;
            } else {
                break;
            }
        }

        let total_len = if playlist.end_list && resolved_count == slots.len() {
            Some(resolved_bytes)
        } else {
            None
        };

        Ok(Self {
            slots,
            resolved_count,
            resolved_bytes,
            total_len,
        })
    }
}

/// A seekable [`ByteSource`] exposing an HLS media playlist as a single
/// contiguous byte stream (including `#EXT-X-MAP` init segments and
/// `#EXT-X-BYTERANGE` sub-ranges).
///
/// Full URLs, query parameters, and credentials are never included in `Debug`,
/// `Display`, logs, or errors.
pub struct HlsSegmentSource {
    label: String,
    playlist: HlsMediaPlaylist,
    selected_variant: Option<HlsVariant>,
    fetcher: Arc<dyn HlsSegmentFetcher>,
    layout: Mutex<SegmentLayout>,
    cancel: AtomicBool,
    max_read: usize,
}

impl HlsSegmentSource {
    /// Open an HLS `.m3u8` URL with default [`HlsConfig`].
    ///
    /// If the URL resolves to a master playlist, the best variant is selected
    /// automatically and its media playlist is fetched.
    pub fn open(url: impl Into<String>) -> Result<Self, SourceError> {
        Self::open_with_config(url, HlsConfig::default())
    }

    /// Open an HLS `.m3u8` URL with explicit [`HlsConfig`].
    pub fn open_with_config(
        url: impl Into<String>,
        config: HlsConfig,
    ) -> Result<Self, SourceError> {
        let raw_url = url.into();
        let parsed = parse_url(&raw_url)?;
        let label = redact_url(parsed.as_str());
        let cancel = AtomicBool::new(false);
        let max_bytes = config.max_playlist_bytes.min(MAX_HLS_PLAYLIST_BYTES);
        let (final_url, body) = fetch_playlist_text(&parsed, &config.http, max_bytes, &cancel)?;

        match parse_playlist(&body, Some(final_url.as_str()))? {
            HlsPlaylist::Media(media) => {
                let fetcher: Arc<dyn HlsSegmentFetcher> =
                    Arc::new(HttpSegmentFetcher::new(config.http.clone()));
                Self::build(label, media, None, fetcher, config)
            }
            HlsPlaylist::Master(master) => {
                let variant = master
                    .select_best_variant_capped(config.max_bandwidth, config.max_height)
                    .cloned()
                    .ok_or(SourceError::InvalidPlaylist(
                        "master playlist has no variants",
                    ))?;
                let variant_url = parse_url(&variant.uri)?;
                let (media_url, media_body) =
                    fetch_playlist_text(&variant_url, &config.http, max_bytes, &cancel)?;
                match parse_playlist(&media_body, Some(media_url.as_str()))? {
                    HlsPlaylist::Media(media) => {
                        let fetcher: Arc<dyn HlsSegmentFetcher> =
                            Arc::new(HttpSegmentFetcher::new(config.http.clone()));
                        Self::build(label, media, Some(variant), fetcher, config)
                    }
                    HlsPlaylist::Master(_) => {
                        Err(SourceError::InvalidPlaylist("nested master playlist"))
                    }
                }
            }
        }
    }

    /// Build a segment source from an already-parsed [`HlsMediaPlaylist`] using
    /// the default HTTP range fetcher.
    pub fn from_playlist(
        playlist: HlsMediaPlaylist,
        config: HlsConfig,
    ) -> Result<Self, SourceError> {
        let label = playlist
            .segments
            .first()
            .map(|seg| redact_uri_for_log(&seg.uri))
            .unwrap_or_else(|| "<redacted-url>".to_owned());
        let fetcher: Arc<dyn HlsSegmentFetcher> =
            Arc::new(HttpSegmentFetcher::new(config.http.clone()));
        Self::build(label, playlist, None, fetcher, config)
    }

    /// Build a segment source with a custom [`HlsSegmentFetcher`] (e.g.
    /// in-memory segments for tests or custom caching layers).
    pub fn from_fetcher(
        playlist: HlsMediaPlaylist,
        label: impl Into<String>,
        fetcher: Arc<dyn HlsSegmentFetcher>,
        config: HlsConfig,
    ) -> Result<Self, SourceError> {
        let raw_label = label.into();
        let safe_label = redact_uri_for_log(&raw_label);
        Self::build(safe_label, playlist, None, fetcher, config)
    }

    fn build(
        label: String,
        playlist: HlsMediaPlaylist,
        selected_variant: Option<HlsVariant>,
        fetcher: Arc<dyn HlsSegmentFetcher>,
        config: HlsConfig,
    ) -> Result<Self, SourceError> {
        let layout = SegmentLayout::from_playlist(&playlist)?;
        let source = Self {
            label,
            playlist,
            selected_variant,
            fetcher,
            layout: Mutex::new(layout),
            cancel: AtomicBool::new(false),
            max_read: config.http.max_read.min(MAX_READ),
        };
        if source.playlist.end_list
            && source.playlist.segments.len() <= config.eager_probe_segment_limit
        {
            source.resolve_until(u64::MAX)?;
        }
        Ok(source)
    }

    /// Redacted `scheme://host` label safe for logs and UI.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Parsed media playlist backing this source.
    pub fn playlist(&self) -> &HlsMediaPlaylist {
        &self.playlist
    }

    /// Variant selected from a master playlist, if opened via a master URL.
    pub fn selected_variant(&self) -> Option<&HlsVariant> {
        self.selected_variant.as_ref()
    }

    /// Resolve segment byte lengths sequentially until `resolved_bytes > target_offset`
    /// or all slots are resolved.
    fn resolve_until(&self, target_offset: u64) -> Result<(), SourceError> {
        loop {
            if self.cancel.load(Ordering::SeqCst) {
                return Err(SourceError::Cancelled);
            }
            let next_to_probe = {
                let layout = self.layout.lock().map_err(|_| SourceError::Poisoned)?;
                if layout.resolved_count >= layout.slots.len()
                    || layout.resolved_bytes > target_offset
                {
                    return Ok(());
                }
                let slot = &layout.slots[layout.resolved_count];
                (layout.resolved_count, slot.uri.clone(), slot.byte_range)
            };

            let (idx, uri, byte_range) = next_to_probe;
            let len = if let Some(br) = byte_range {
                br.length
            } else {
                let seg = self.fetcher.open_segment(&uri)?;
                seg.len().ok_or(SourceError::InvalidPlaylist(
                    "segment has unknown byte length",
                ))?
            };

            let mut layout = self.layout.lock().map_err(|_| SourceError::Poisoned)?;
            if layout.resolved_count != idx {
                continue;
            }
            let start = layout.resolved_bytes;
            let end = start.checked_add(len).ok_or(SourceError::OffsetOverflow)?;
            layout.slots[idx].logical_start = Some(start);
            layout.slots[idx].length = Some(len);
            layout.resolved_bytes = end;
            layout.resolved_count += 1;

            // Advance through any following slots whose length is already known.
            while layout.resolved_count < layout.slots.len() {
                let next_idx = layout.resolved_count;
                let Some(next_len) = layout.slots[next_idx].length else {
                    break;
                };
                let next_start = layout.resolved_bytes;
                let next_end = next_start
                    .checked_add(next_len)
                    .ok_or(SourceError::OffsetOverflow)?;
                layout.slots[next_idx].logical_start = Some(next_start);
                layout.resolved_bytes = next_end;
                layout.resolved_count += 1;
            }

            if self.playlist.end_list && layout.resolved_count == layout.slots.len() {
                layout.total_len = Some(layout.resolved_bytes);
            }
        }
    }

    fn locate_slot(&self, offset: u64) -> Result<Option<(String, u64, u64)>, SourceError> {
        self.resolve_until(offset)?;
        let layout = self.layout.lock().map_err(|_| SourceError::Poisoned)?;
        if offset >= layout.resolved_bytes {
            return Ok(None);
        }
        let resolved = &layout.slots[..layout.resolved_count];
        let pos = resolved
            .binary_search_by(|slot| {
                let start = slot.logical_start.unwrap_or(0);
                let len = slot.length.unwrap_or(0);
                let end = start.saturating_add(len);
                if offset < start {
                    std::cmp::Ordering::Greater
                } else if offset >= end {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .ok();
        let Some(idx) = pos else {
            return Ok(None);
        };
        let slot = &resolved[idx];
        let start = slot.logical_start.unwrap_or(0);
        let len = slot.length.unwrap_or(0);
        let in_slot = offset - start;
        let remaining_in_slot = len.saturating_sub(in_slot);
        let base_offset = slot.byte_range.map_or(0, |br| br.offset);
        let src_offset = base_offset
            .checked_add(in_slot)
            .ok_or(SourceError::OffsetOverflow)?;
        Ok(Some((slot.uri.clone(), src_offset, remaining_in_slot)))
    }
}

impl fmt::Debug for HlsSegmentSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HlsSegmentSource")
            .field("label", &self.label)
            .field("segments", &self.playlist.segments.len())
            .field("is_live", &self.playlist.is_live())
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

impl fmt::Display for HlsSegmentSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "HlsSegmentSource({}, segments={}, live={})",
            self.label,
            self.playlist.segments.len(),
            self.playlist.is_live()
        )
    }
}

impl ByteSource for HlsSegmentSource {
    fn len(&self) -> Option<u64> {
        self.layout.lock().ok().and_then(|layout| layout.total_len)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, SourceError> {
        if buf.is_empty() {
            return Ok(0);
        }
        if buf.len() > self.max_read {
            return Err(SourceError::ReadTooLarge { max: self.max_read });
        }
        if self.cancel.load(Ordering::SeqCst) {
            return Err(SourceError::Cancelled);
        }

        let mut written = 0usize;
        while written < buf.len() {
            if self.cancel.load(Ordering::SeqCst) {
                return Err(SourceError::Cancelled);
            }
            let cur_offset = offset
                .checked_add(written as u64)
                .ok_or(SourceError::OffsetOverflow)?;
            let Some((uri, src_offset, remaining_in_slot)) = self.locate_slot(cur_offset)? else {
                break;
            };
            if remaining_in_slot == 0 {
                break;
            }
            let want = usize::try_from(remaining_in_slot.min((buf.len() - written) as u64))
                .map_err(|_| SourceError::OffsetOverflow)?;
            let seg = self.fetcher.open_segment(&uri)?;
            let n = seg.read_at(src_offset, &mut buf[written..written + want])?;
            if n == 0 {
                return Err(SourceError::ShortBody {
                    expected: want as u64,
                    received: 0,
                });
            }
            written = written.checked_add(n).ok_or(SourceError::OffsetOverflow)?;
        }
        Ok(written)
    }

    fn is_finalized(&self) -> bool {
        self.playlist.end_list
    }

    fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.fetcher.cancel();
    }
}

fn fetch_playlist_text(
    initial: &Url,
    config: &HttpConfig,
    max_bytes: usize,
    cancel: &AtomicBool,
) -> Result<(Url, String), SourceError> {
    let agent = build_agent(config);
    let mut current = initial.clone();
    let mut redirects = 0u32;

    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(SourceError::Cancelled);
        }
        let mut response = agent
            .get(current.as_str())
            .header("Accept-Encoding", "identity")
            .call()
            .map_err(|err| map_hls_http_error(err, cancel))?;

        let status = response.status().as_u16();
        if is_redirect(status) {
            if redirects >= HTTP_MAX_REDIRECTS {
                return Err(SourceError::RedirectLimit);
            }
            let location = header(&response, "location")
                .ok_or(SourceError::RedirectRejected("missing location"))?;
            let next = resolve_redirect(&current, location)?;
            log::debug!(
                "hls redirect status {status} {} -> {}",
                redact_url(current.as_str()),
                redact_url(next.as_str())
            );
            current = next;
            redirects = redirects
                .checked_add(1)
                .ok_or(SourceError::OffsetOverflow)?;
            continue;
        }
        if status != 200 {
            return Err(SourceError::HttpStatus(status));
        }

        log::debug!("hls get {} status {status}", redact_url(current.as_str()));
        let mut reader = response.body_mut().as_reader();
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            if cancel.load(Ordering::SeqCst) {
                return Err(SourceError::Cancelled);
            }
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if bytes.len().saturating_add(n) > max_bytes {
                        return Err(SourceError::PlaylistTooLarge { max: max_bytes });
                    }
                    bytes.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::TimedOut => return Err(SourceError::Timeout),
                Err(_) => return Err(SourceError::Transport("io")),
            }
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| SourceError::InvalidPlaylist("playlist is not valid utf-8"))?;
        return Ok((current, text));
    }
}

fn map_hls_http_error(error: ureq::Error, cancel: &AtomicBool) -> SourceError {
    if cancel.load(Ordering::SeqCst) {
        return SourceError::Cancelled;
    }
    match error {
        ureq::Error::Timeout(_) => SourceError::Timeout,
        ureq::Error::TooManyRedirects => SourceError::RedirectLimit,
        ureq::Error::BadUri(_) => SourceError::InvalidUrl,
        ureq::Error::HostNotFound => SourceError::Transport("host not found"),
        ureq::Error::ConnectionFailed => SourceError::Transport("connection failed"),
        ureq::Error::Protocol(_) => SourceError::Transport("protocol"),
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) => SourceError::Transport("tls"),
        ureq::Error::Io(e) if e.kind() == io::ErrorKind::TimedOut => SourceError::Timeout,
        ureq::Error::Io(_) => SourceError::Transport("io"),
        _ => SourceError::Transport("http"),
    }
}

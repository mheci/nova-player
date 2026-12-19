//! Parsing and validation of `yt-dlp --dump-single-json` output.

use std::fmt;
use std::path::Path;

use serde_json::{Map, Value};
use url::Url;

use crate::config::{cookies_for_url_from_netscape_file, domain_matches, path_matches};
use crate::error::YtdlpError;
use crate::headers::Headers;
use crate::urls::{allows_credential_forwarding, StreamUrl};

const MAX_TEXT_CHARS: usize = 512;
const MAX_FORMAT_HEIGHT: u32 = 16_384;
const MAX_FORMAT_WIDTH: u32 = 65_535;
const MAX_SAMPLE_RATE: u32 = 384_000;
const MAX_AUDIO_CHANNELS: u32 = 64;
const MAX_BITRATE_KBPS: f64 = 1_000_000.0;

/// A single video's metadata and direct formats.
#[derive(Clone, PartialEq)]
pub struct VideoInfo {
    /// Sanitized for display; empty when the extractor omitted it.
    pub title: String,
    pub uploader: Option<String>,
    pub duration_secs: Option<f64>,
    pub is_live: bool,
    pub extractor: Option<String>,
    /// Parsed formats, including DRM/HLS entries that selection will reject.
    pub formats: Vec<Format>,
}

impl VideoInfo {
    /// The sanitized title, or a stable placeholder.
    pub fn display_title(&self) -> &str {
        if self.title.is_empty() {
            "Untitled video"
        } else {
            &self.title
        }
    }

    /// Formats that carry a direct, unencrypted HTTP(S) URL.
    pub fn playable_formats(&self) -> impl Iterator<Item = &Format> {
        self.formats.iter().filter(|format| format.is_playable())
    }
}

impl fmt::Debug for VideoInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VideoInfo")
            .field("title", &self.title)
            .field("uploader", &self.uploader)
            .field("duration_secs", &self.duration_secs)
            .field("is_live", &self.is_live)
            .field("extractor", &self.extractor)
            .field("formats", &self.formats)
            .finish()
    }
}

/// One format advertised by yt-dlp.
#[derive(Clone, PartialEq)]
pub struct Format {
    pub format_id: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub container: Option<String>,
    pub protocol: String,
    /// yt-dlp's `tbr` value: total average bitrate in kbps.
    pub total_bitrate_kbps: Option<f64>,
    /// yt-dlp's `vbr` value in kbps.
    pub video_bitrate_kbps: Option<f64>,
    /// yt-dlp's `abr` value in kbps.
    pub audio_bitrate_kbps: Option<f64>,
    pub language: Option<String>,
    pub sample_rate_hz: Option<u32>,
    pub channels: Option<u32>,
    pub filesize: Option<u64>,
    pub filesize_approx: Option<u64>,
    pub has_drm: bool,
    pub is_storyboard: bool,
    url: StreamUrl,
    headers: Headers,
}

impl Format {
    /// The direct media URL. Do not log it.
    pub fn url(&self) -> &StreamUrl {
        &self.url
    }

    /// Headers required for the direct request. Values are not logged.
    pub fn headers(&self) -> &Headers {
        &self.headers
    }

    pub fn has_video(&self) -> bool {
        self.video_codec.is_some()
    }

    pub fn has_audio(&self) -> bool {
        self.audio_codec.is_some()
    }

    /// A plain HTTP(S) GET is enough to fetch this format.
    pub fn is_direct_http(&self) -> bool {
        matches!(self.protocol.as_str(), "http" | "https")
    }

    /// Direct, unencrypted, and not a storyboard.
    pub fn is_playable(&self) -> bool {
        self.is_direct_http()
            && !self.has_drm
            && !self.is_storyboard
            && (self.has_video() || self.has_audio())
    }
}

impl fmt::Debug for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Format")
            .field("format_id", &self.format_id)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("fps", &self.fps)
            .field("video_codec", &self.video_codec)
            .field("audio_codec", &self.audio_codec)
            .field("container", &self.container)
            .field("protocol", &self.protocol)
            .field("total_bitrate_kbps", &self.total_bitrate_kbps)
            .field("video_bitrate_kbps", &self.video_bitrate_kbps)
            .field("audio_bitrate_kbps", &self.audio_bitrate_kbps)
            .field("language", &self.language)
            .field("sample_rate_hz", &self.sample_rate_hz)
            .field("channels", &self.channels)
            .field("filesize", &self.filesize)
            .field("filesize_approx", &self.filesize_approx)
            .field("has_drm", &self.has_drm)
            .field("is_storyboard", &self.is_storyboard)
            .field("url", &self.url)
            .field("headers", &self.headers)
            .finish()
    }
}

/// Parse `yt-dlp --dump-single-json` output for one video.
///
/// Playlists, multi-video results, upcoming streams, unavailable videos and
/// malformed structural fields are rejected. Individual unusable formats
/// (no URL, POST request data, fragments, DRM, storyboards) are kept only when
/// they still describe a direct HTTP format; DRM/storyboard entries are
/// retained with flags so selection can report a precise error.
pub fn parse_metadata(json: &str) -> Result<VideoInfo, YtdlpError> {
    parse_metadata_with_context(json, None, &Headers::default(), None)
}

pub(crate) fn parse_metadata_with_context(
    json: &str,
    page_url: Option<&str>,
    configured_headers: &Headers,
    cookie_file: Option<&Path>,
) -> Result<VideoInfo, YtdlpError> {
    let value: Value = serde_json::from_str(json).map_err(|_| YtdlpError::InvalidJson)?;
    let object = value
        .as_object()
        .ok_or(YtdlpError::InvalidMetadata("root"))?;

    if object
        .get("_type")
        .and_then(Value::as_str)
        .is_some_and(|kind| {
            kind.eq_ignore_ascii_case("playlist") || kind.eq_ignore_ascii_case("compat_list")
        })
        || object
            .get("entries")
            .is_some_and(|entries| !entries.is_null())
    {
        return Err(YtdlpError::PlaylistUnsupported);
    }
    if object
        .get("_type")
        .and_then(Value::as_str)
        .is_some_and(|kind| !kind.eq_ignore_ascii_case("video"))
    {
        return Err(YtdlpError::InvalidMetadata("_type"));
    }

    let live_status = object
        .get("live_status")
        .and_then(Value::as_str)
        .map(|status| status.trim().to_ascii_lowercase());
    if live_status.as_deref() == Some("is_upcoming")
        || object
            .get("availability")
            .and_then(Value::as_str)
            .is_some_and(|availability| availability.trim().eq_ignore_ascii_case("upcoming"))
    {
        return Err(YtdlpError::Upcoming);
    }

    if let Some(availability) = object.get("availability").and_then(Value::as_str) {
        let availability = availability.trim().to_ascii_lowercase();
        if !availability.is_empty() && !matches!(availability.as_str(), "public" | "unlisted") {
            return Err(YtdlpError::Unavailable);
        }
    }

    let title = match object.get("title") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(title)) => sanitize_text(title),
        Some(_) => return Err(YtdlpError::InvalidMetadata("title")),
    };
    let uploader = optional_text(object.get("uploader"), "uploader")?;
    let extractor = optional_text(object.get("extractor"), "extractor")?;
    let duration_secs = object
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|duration| duration.is_finite() && *duration >= 0.0);
    let inherited_headers = parse_headers(object.get("http_headers"), "http_headers")?;
    let inherited_cookies = object.get("cookies").and_then(Value::as_str);

    let effective_page_url = page_url.or_else(|| {
        object
            .get("webpage_url")
            .and_then(Value::as_str)
            .filter(|u| !u.trim().is_empty())
    });

    let ctx = FormatHeaderContext {
        page_url: effective_page_url,
        configured_headers,
        inherited_headers: &inherited_headers,
        inherited_cookies,
        cookie_file,
    };

    let mut formats = Vec::new();
    let mut seen = std::collections::HashSet::new();
    match object.get("formats") {
        None | Some(Value::Null) => {}
        Some(Value::Array(entries)) => {
            for entry in entries {
                let Some(object) = entry.as_object() else {
                    continue;
                };
                if let Some(format) = parse_format(object, &ctx, None) {
                    if seen.insert(format.format_id.clone()) {
                        formats.push(format);
                    }
                }
            }
        }
        Some(_) => return Err(YtdlpError::InvalidMetadata("formats")),
    }
    if formats.is_empty() {
        if let Some(format) = parse_format(object, &ctx, Some("default")) {
            formats.push(format);
        }
    }

    let is_live = match live_status.as_deref() {
        Some("is_live") => true,
        Some("post_live" | "was_live" | "not_live") => false,
        _ => object
            .get("is_live")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };

    Ok(VideoInfo {
        title,
        uploader,
        duration_secs,
        is_live,
        extractor,
        formats,
    })
}

struct FormatHeaderContext<'a> {
    page_url: Option<&'a str>,
    configured_headers: &'a Headers,
    inherited_headers: &'a Headers,
    inherited_cookies: Option<&'a str>,
    cookie_file: Option<&'a Path>,
}

fn parse_format(
    object: &Map<String, Value>,
    ctx: &FormatHeaderContext<'_>,
    fallback_id: Option<&str>,
) -> Option<Format> {
    if ["unavailable", "broken", "fragmented_broken"]
        .iter()
        .any(|key| truthy(object.get(*key)))
    {
        return None;
    }
    if object
        .get("availability")
        .and_then(Value::as_str)
        .is_some_and(|availability| !availability.eq_ignore_ascii_case("available"))
    {
        return None;
    }
    if object
        .get("request_data")
        .is_some_and(|value| !value.is_null())
        || object
            .get("fragments")
            .and_then(Value::as_array)
            .is_some_and(|fragments| !fragments.is_empty())
        || object
            .get("fragment_base_url")
            .is_some_and(|value| !value.is_null())
        || object
            .get("manifest_url")
            .is_some_and(|value| !value.is_null())
        || object
            .get("is_dash_periods")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return None;
    }

    let format_id = match object.get("format_id") {
        Some(Value::String(id)) if valid_format_id(id.trim()) => id.trim().to_owned(),
        None | Some(Value::Null) => fallback_id?.to_owned(),
        _ => return None,
    };
    let url = object
        .get("url")
        .and_then(Value::as_str)
        .and_then(|url| StreamUrl::parse(url).ok())?;
    let protocol = parse_protocol(object.get("protocol"), &url)?;
    let video_codec = parse_codec(object.get("vcodec"));
    let audio_codec = parse_codec(object.get("acodec"));
    if video_codec.is_none() && audio_codec.is_none() {
        return None;
    }
    let own_headers = if object
        .get("http_headers")
        .is_some_and(|value| !value.is_null())
    {
        parse_headers(object.get("http_headers"), "http_headers").ok()?
    } else {
        Headers::default()
    };

    let allow_creds = ctx
        .page_url
        .is_none_or(|page| allows_credential_forwarding(page, url.as_str()));
    let scoped_configured = ctx.configured_headers.filter_for_target(allow_creds);
    let scoped_inherited = ctx.inherited_headers.filter_for_target(allow_creds);
    // Format-level headers supplied explicitly for this direct URL are also
    // scrubbed of credentials when the format URL downgrades to plain HTTP from
    // an HTTPS page, or points at an unrelated host when no explicit per-format
    // domain cookie is present.
    let scoped_own = if ctx
        .page_url
        .is_some_and(|p| p.starts_with("https://") && url.scheme() != "https")
    {
        own_headers.filter_for_target(false)
    } else {
        own_headers
    };

    let mut headers = scoped_configured
        .merged(&scoped_inherited)
        .ok()?
        .merged(&scoped_own)
        .ok()?;

    // Propagate domain/path/Secure-matched cookies from yt-dlp's `cookies`
    // field and any configured Netscape `CookieSource::File`.
    let mut extra_cookies: Vec<(String, String)> = Vec::new();
    if let Some(format_cookies) = object.get("cookies").and_then(Value::as_str) {
        extra_cookies.extend(parse_ytdlp_cookies_field(format_cookies, url.as_str()));
    } else if let Some(top_cookies) = ctx.inherited_cookies {
        extra_cookies.extend(parse_ytdlp_cookies_field(top_cookies, url.as_str()));
    }
    if let Some(cookie_path) = ctx.cookie_file {
        extra_cookies.extend(cookies_for_url_from_netscape_file(
            cookie_path,
            url.as_str(),
        ));
    }
    if !extra_cookies.is_empty() {
        headers = headers.with_cookie_pairs(&extra_cookies).ok()?;
    }

    let container = object
        .get("container")
        .and_then(Value::as_str)
        .and_then(clean_container)
        .or_else(|| {
            object
                .get("ext")
                .and_then(Value::as_str)
                .and_then(clean_container)
        });
    let filesize = object.get("filesize").and_then(Value::as_u64);
    let filesize_approx = object.get("filesize_approx").and_then(Value::as_u64);

    Some(Format {
        format_id,
        width: dimension(object.get("width"), MAX_FORMAT_WIDTH),
        height: dimension(object.get("height"), MAX_FORMAT_HEIGHT),
        fps: finite_number(object.get("fps")).filter(|fps| *fps > 0.0 && *fps <= 1_000.0),
        video_codec,
        audio_codec,
        container,
        protocol,
        total_bitrate_kbps: bitrate(object.get("tbr")),
        video_bitrate_kbps: bitrate(object.get("vbr")),
        audio_bitrate_kbps: bitrate(object.get("abr")),
        language: object
            .get("language")
            .and_then(Value::as_str)
            .and_then(clean_language),
        sample_rate_hz: dimension(object.get("asr"), MAX_SAMPLE_RATE),
        channels: dimension(object.get("audio_channels"), MAX_AUDIO_CHANNELS),
        filesize,
        filesize_approx,
        has_drm: truthy(object.get("has_drm")) || truthy(object.get("is_drm")),
        is_storyboard: truthy(object.get("is_storyboard")),
        url,
        headers,
    })
}

/// Parse yt-dlp's `cookies` string (newline- or Set-Cookie-style entries with
/// optional `Domain`, `Path`, `Secure` attributes) and return `(name, value)`
/// pairs matching `media_url`.
fn parse_ytdlp_cookies_field(raw: &str, media_url: &str) -> Vec<(String, String)> {
    let Ok(parsed) = Url::parse(media_url) else {
        return Vec::new();
    };
    let Some(host) = parsed.host_str() else {
        return Vec::new();
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let req_path = if parsed.path().is_empty() {
        "/"
    } else {
        parsed.path()
    };
    let is_https = parsed.scheme() == "https";

    let mut out = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut segments = line.split(';').map(str::trim);
        let Some(first) = segments.next() else {
            continue;
        };
        let Some((name, val)) = first.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let val = val.trim().trim_matches('"');
        if name.is_empty()
            || name
                .chars()
                .any(|c| c.is_control() || matches!(c, ';' | '=' | ' '))
            || val.chars().any(|c| c.is_control() || c == ';')
        {
            continue;
        }
        let mut domain_attr: Option<String> = None;
        let mut path_attr = "/";
        let mut secure_only = false;
        for attr in segments {
            if attr.eq_ignore_ascii_case("secure") {
                secure_only = true;
            } else if let Some((k, v)) = attr.split_once('=') {
                let k = k.trim();
                let v = v.trim().trim_matches('"');
                if k.eq_ignore_ascii_case("domain") {
                    domain_attr = Some(
                        v.trim_start_matches('.')
                            .trim_end_matches('.')
                            .to_ascii_lowercase(),
                    );
                } else if k.eq_ignore_ascii_case("path") && !v.is_empty() {
                    path_attr = v;
                }
            }
        }
        if secure_only && !is_https {
            continue;
        }
        if let Some(ref dom) = domain_attr {
            if !domain_matches(&host, dom, true) {
                continue;
            }
        }
        if !path_matches(req_path, path_attr) {
            continue;
        }
        out.push((name.to_owned(), val.to_owned()));
    }
    out
}

fn parse_protocol(value: Option<&Value>, url: &StreamUrl) -> Option<String> {
    match value {
        None | Some(Value::Null) => Some(url.scheme().to_owned()),
        Some(Value::String(protocol)) => {
            let protocol = protocol.trim();
            if protocol.is_empty()
                || protocol.len() > 64
                || !protocol.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'+' | b'.')
                })
            {
                return None;
            }
            Some(protocol.to_ascii_lowercase())
        }
        Some(_) => None,
    }
}

fn parse_codec(value: Option<&Value>) -> Option<String> {
    let codec = value?.as_str()?.trim();
    if codec.is_empty()
        || codec.len() > 128
        || codec.eq_ignore_ascii_case("none")
        || !codec
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'+'))
    {
        return None;
    }
    Some(codec.to_owned())
}

fn clean_container(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 32
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'+'))
    {
        return None;
    }
    Some(value.to_owned())
}

fn clean_language(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return None;
    }
    Some(value.to_owned())
}

fn parse_headers(value: Option<&Value>, field: &'static str) -> Result<Headers, YtdlpError> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(Headers::default());
    };
    let object = value
        .as_object()
        .ok_or(YtdlpError::InvalidMetadata(field))?;
    let mut pairs = Vec::with_capacity(object.len());
    for (name, value) in object {
        let value = value.as_str().ok_or(YtdlpError::InvalidMetadata(field))?;
        pairs.push((name.as_str(), value));
    }
    Headers::from_pairs(pairs).map_err(|_| YtdlpError::InvalidMetadata(field))
}

fn optional_text(value: Option<&Value>, field: &'static str) -> Result<Option<String>, YtdlpError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let text = sanitize_text(text);
            Ok((!text.is_empty()).then_some(text))
        }
        Some(_) => Err(YtdlpError::InvalidMetadata(field)),
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(value)) => *value,
        Some(Value::String(value)) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "true" | "yes" | "maybe"
        ),
        _ => false,
    }
}

fn valid_format_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn dimension(value: Option<&Value>, max: u32) -> Option<u32> {
    value
        .and_then(Value::as_u64)
        .and_then(|number| u32::try_from(number).ok())
        .filter(|number| *number > 0 && *number <= max)
}

fn finite_number(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite() && *number >= 0.0)
}

fn bitrate(value: Option<&Value>) -> Option<f64> {
    finite_number(value).filter(|number| *number <= MAX_BITRATE_KBPS)
}

/// Remove controls, bidi overrides and excessive whitespace from display text.
pub fn sanitize_text(text: &str) -> String {
    let mut result = String::new();
    let mut chars = 0usize;
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_control() || matches!(ch as u32, 0x202A..=0x202E | 0x2066..=0x2069) {
            pending_space = !result.is_empty();
            continue;
        }
        if ch.is_whitespace() {
            pending_space = !result.is_empty();
            continue;
        }
        if chars == MAX_TEXT_CHARS {
            break;
        }
        if pending_space {
            result.push(' ');
            chars += 1;
            pending_space = false;
        }
        result.push(ch);
        chars += 1;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{parse_metadata, parse_metadata_with_context, sanitize_text, VideoInfo};
    use crate::error::YtdlpError;
    use crate::headers::Headers;

    fn basic() -> VideoInfo {
        parse_metadata(include_str!("../tests/fixtures/basic.json")).unwrap()
    }

    #[test]
    fn parses_title_duration_and_formats() {
        std::env::set_var("NOVA_MUTE", "1");
        let info = basic();
        assert_eq!(info.title, "Example Video Title");
        assert_eq!(info.duration_secs, Some(125.5));
        assert!(!info.is_live);
        assert_eq!(info.formats.len(), 4);
        assert_eq!(info.playable_formats().count(), 3);
    }

    #[test]
    fn merges_top_level_and_format_headers() {
        std::env::set_var("NOVA_MUTE", "1");
        let info = basic();
        let combined = info
            .formats
            .iter()
            .find(|format| format.format_id == "18")
            .unwrap();
        assert_eq!(
            combined.headers().get("User-Agent"),
            Some("FormatAgent/1.0")
        );
        assert_eq!(
            combined.headers().get("Referer"),
            Some("https://fixture.test/watch")
        );
        assert_eq!(combined.headers().get("Cookie"), Some("session=SECRET"));
        let video = info
            .formats
            .iter()
            .find(|format| format.format_id == "137")
            .unwrap();
        assert_eq!(video.headers().get("User-Agent"), Some("FixtureAgent/1.0"));
        assert_eq!(video.total_bitrate_kbps, Some(4500.0));
        assert_eq!(video.video_bitrate_kbps, Some(4400.0));
        assert_eq!(video.filesize_approx, Some(900_000));
    }

    #[test]
    fn propagates_configured_headers_to_same_site_and_strips_credentials_cross_origin() {
        std::env::set_var("NOVA_MUTE", "1");
        let json = r#"{
            "title": "Scoping Test",
            "http_headers": { "Cookie": "top=SECRET_TOP" },
            "formats": [
                {
                    "format_id": "same_site",
                    "url": "https://cdn.fixture.test/video.mp4",
                    "protocol": "https",
                    "vcodec": "h264",
                    "acodec": "aac",
                    "cookies": "cdn_auth=CDN_TOK; Domain=.fixture.test; Path=/; Secure"
                },
                {
                    "format_id": "cross_origin",
                    "url": "https://thirdparty.other.test/video.mp4",
                    "protocol": "https",
                    "vcodec": "h264",
                    "acodec": "aac"
                }
            ]
        }"#;
        let configured = Headers::from_pairs([
            ("Authorization", "Bearer PAGE_SECRET"),
            ("Accept-Language", "en-US"),
        ])
        .unwrap();
        let info = parse_metadata_with_context(
            json,
            Some("https://fixture.test/watch?v=1"),
            &configured,
            None,
        )
        .unwrap();
        let same = &info.formats[0];
        assert_eq!(
            same.headers().get("Authorization"),
            Some("Bearer PAGE_SECRET")
        );
        assert_eq!(same.headers().get("Accept-Language"), Some("en-US"));
        assert_eq!(
            same.headers().get("Cookie"),
            Some("top=SECRET_TOP; cdn_auth=CDN_TOK")
        );

        let cross = &info.formats[1];
        assert_eq!(cross.headers().get("Authorization"), None);
        assert_eq!(cross.headers().get("Cookie"), None);
        assert_eq!(cross.headers().get("Accept-Language"), Some("en-US"));
    }

    #[test]
    fn debug_never_leaks_format_urls_or_header_values() {
        std::env::set_var("NOVA_MUTE", "1");
        let info = basic();
        let debug = format!("{info:?}");
        assert!(!debug.contains("SECRET"));
        assert!(!debug.contains("token="));
        assert!(!debug.contains("cdn.fixture.test/v/"));
        assert!(debug.contains("cdn.fixture.test/…"));
    }

    #[test]
    fn rejects_playlists_upcoming_and_private_videos() {
        std::env::set_var("NOVA_MUTE", "1");
        assert!(matches!(
            parse_metadata(include_str!("../tests/fixtures/playlist.json")),
            Err(YtdlpError::PlaylistUnsupported)
        ));
        assert!(matches!(
            parse_metadata(include_str!("../tests/fixtures/upcoming.json")),
            Err(YtdlpError::Upcoming)
        ));
        assert!(matches!(
            parse_metadata(include_str!("../tests/fixtures/private.json")),
            Err(YtdlpError::Unavailable)
        ));
    }

    #[test]
    fn rejects_invalid_json_and_structural_fields() {
        std::env::set_var("NOVA_MUTE", "1");
        assert!(matches!(
            parse_metadata("{not json"),
            Err(YtdlpError::InvalidJson)
        ));
        assert!(matches!(
            parse_metadata(r#"{"title":42}"#),
            Err(YtdlpError::InvalidMetadata("title"))
        ));
        assert!(matches!(
            parse_metadata(r#"{"formats":42}"#),
            Err(YtdlpError::InvalidMetadata("formats"))
        ));
        assert!(matches!(
            parse_metadata(r#"{"http_headers":{"X-Test":42}}"#),
            Err(YtdlpError::InvalidMetadata("http_headers"))
        ));
        assert!(matches!(
            parse_metadata(r#"{"_type":"url","url":"https://e.test/page"}"#),
            Err(YtdlpError::InvalidMetadata("_type"))
        ));
    }

    #[test]
    fn skips_formats_that_need_post_fragments_or_manifests() {
        std::env::set_var("NOVA_MUTE", "1");
        for json in [
            r#"{"formats":[{"format_id":"1","url":"https://e.test/v","protocol":"https","vcodec":"h264","acodec":"aac","request_data":{"x":"1"}}]}"#,
            r#"{"formats":[{"format_id":"1","url":"https://e.test/v","protocol":"https","vcodec":"h264","acodec":"aac","fragments":[{"url":"https://e.test/f"}]}]}"#,
            r#"{"formats":[{"format_id":"1","url":"https://e.test/v","protocol":"https","vcodec":"h264","acodec":"aac","manifest_url":"https://e.test/m"}]}"#,
        ] {
            assert!(parse_metadata(json).unwrap().formats.is_empty(), "{json}");
        }
    }

    #[test]
    fn accepts_top_level_single_format() {
        std::env::set_var("NOVA_MUTE", "1");
        let info = parse_metadata(
            r#"{"title":"One","url":"https://e.test/v","protocol":"https","vcodec":"h264","acodec":"aac","format_id":"x"}"#,
        )
        .unwrap();
        assert_eq!(info.formats.len(), 1);
        assert_eq!(info.formats[0].format_id, "x");
        assert!(info.formats[0].is_playable());
    }

    #[test]
    fn sanitizes_controls_bidi_and_whitespace() {
        std::env::set_var("NOVA_MUTE", "1");
        assert_eq!(
            sanitize_text("  Example\u{202e}  Video\nTitle  "),
            "Example Video Title"
        );
        assert_eq!(sanitize_text(&"a".repeat(600)).chars().count(), 512);
        assert_eq!(sanitize_text(""), "");
    }
}

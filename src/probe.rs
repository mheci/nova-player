//! Media inspection: local files go through `nova-media`/Symphonia in-process;
//! ffprobe is reserved for the FFmpeg playback path (remote URLs and explicit
//! opt-outs). Probe calls are synchronous; UI callers should offload them.

use std::borrow::Cow;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{mpsc::sync_channel, Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use nova_media::{MediaFile, TrackKind};
use serde::{Deserialize, Serialize};

use crate::{net_rtsp, net_smb, net_webdav};

const VERSION_TIMEOUT: Duration = Duration::from_secs(3);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const URL_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_TOOL_OUTPUT: usize = 4 * 1024 * 1024;
const MAX_HTTP_HEADERS: usize = 32;
const MAX_HEADER_NAME: usize = 64;
const MAX_HEADER_VALUE: usize = 4096;
const MAX_HEADER_BLOCK: usize = 32 * 1024;
static FFMPEG_STATUS: OnceLock<Result<(), Arc<ProbeError>>> = OnceLock::new();

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaInfo {
    pub duration: f64, // seconds; 0 if unknown
    pub width: u32,
    pub height: u32,
    pub rotation: i32, // stream rotation metadata, degrees
    pub fps: f64,
    pub video_codec: String,
    pub audio_codec: String,
    pub has_audio: bool,
    pub has_video: bool,
    pub title: Option<String>,
    pub audio_tracks: Vec<TrackInfo>,
    pub subtitle_tracks: Vec<TrackInfo>,
    /// Sorted by start time. The lookup helpers treat this as read-only.
    pub chapters: Vec<ChapterInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackInfo {
    pub index: u32,
    pub codec: String,
    pub language: Option<String>,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChapterInfo {
    /// Container chapter ID, when the demuxer supplies one.
    pub id: Option<i64>,
    pub start: f64,
    pub end: f64,
    pub title: Option<String>,
}

impl MediaInfo {
    /// Chapter containing `at_time`, using inclusive starts and exclusive ends.
    /// Overlaps select the latest start, then the later chapter in source order.
    pub fn chapter_at(&self, at_time: f64) -> Option<(usize, &ChapterInfo)> {
        if !at_time.is_finite() {
            return None;
        }
        let limit = self
            .chapters
            .partition_point(|chapter| chapter.start <= at_time);
        self.chapters[..limit]
            .iter()
            .enumerate()
            .rev()
            .find(|(_, chapter)| chapter.end > at_time)
    }

    /// Next chapter whose start is strictly after `at_time`.
    pub fn next_chapter(&self, at_time: f64) -> Option<(usize, &ChapterInfo)> {
        if !at_time.is_finite() {
            return None;
        }
        let index = self
            .chapters
            .partition_point(|chapter| chapter.start <= at_time);
        self.chapters.get(index).map(|chapter| (index, chapter))
    }

    /// Chapter before the latest one that has started. At an exact chapter start
    /// this returns the preceding chapter, not the chapter that is just beginning.
    pub fn previous_chapter(&self, at_time: f64) -> Option<(usize, &ChapterInfo)> {
        if !at_time.is_finite() {
            return None;
        }
        let started = self
            .chapters
            .partition_point(|chapter| chapter.start <= at_time);
        started
            .checked_sub(2)
            .and_then(|index| self.chapters.get(index).map(|chapter| (index, chapter)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeErrorKind {
    Dependency,
    Spawn,
    Io,
    Timeout,
    InvalidMedia,
    NoStreams,
    Unsupported,
    InvalidMetadata,
    VideoGeometry,
    HttpForbidden,
    HttpNotFound,
    Network,
    Tls,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeError {
    pub kind: ProbeErrorKind,
    pub message: String,
}

impl ProbeError {
    fn new(kind: ProbeErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProbeError {}

/// The seam the library worker uses to obtain embedded-tag JSON. Keeping it a
/// trait lets enrichment be tested without touching media files.
pub trait Prober: Send + Sync {
    fn probe_json(&self, path: &Path, timeout: Duration) -> Result<String, ProbeError>;
}

/// Real, local-file-only prober. Remote sources are rejected so enrichment
/// never reaches the network, and no tool process is started.
pub struct RustProber;

impl Prober for RustProber {
    fn probe_json(&self, path: &Path, timeout: Duration) -> Result<String, ProbeError> {
        probe_json(path, timeout)
    }
}

/// Named local gap: containers Symphonia cannot demux (for example AVI, WMV
/// and MPEG-TS) use FFmpeg when it is installed, for probing and thumbnails.
pub const LOCAL_FFMPEG_GAP: &str =
    "unsupported local containers (AVI/WMV/TS and other non-Symphonia demuxers)";

/// Read embedded tags from one local file through `nova-media`/Symphonia and
/// return the JSON shape the existing `media_tags` parser consumes.
pub fn probe_json(path: &Path, timeout: Duration) -> Result<String, ProbeError> {
    let source = normalize_source(path)?;
    if source.protocol.is_remote() {
        return Err(ProbeError::new(
            ProbeErrorKind::Unsupported,
            "library probe-enrichment supports local files only",
        ));
    }
    check_local_file(&source.path)?;
    let media = match open_local_media(&source.path) {
        Ok(media) => media,
        Err(_error) if ffmpeg_available() => {
            crate::diag::warn(format_args!("local metadata fallback: {LOCAL_FFMPEG_GAP}"));
            return ffprobe_json_source(&source, timeout);
        }
        Err(error) => return Err(error),
    };
    let mut tags = serde_json::Map::new();
    for (key, value) in media.tags() {
        tags.insert(
            tag_alias(key).to_owned(),
            serde_json::Value::String(value.clone()),
        );
    }
    Ok(serde_json::json!({ "format": { "tags": tags }, "streams": [] }).to_string())
}

/// ffprobe JSON for the named unsupported-local-container fallback.
fn ffprobe_json_source(source: &NormalizedSource, timeout: Duration) -> Result<String, ProbeError> {
    let description = format!("ffprobe for {}", source_display(&source.path));
    let mut command = ffprobe_command();
    command.arg(&source.path);
    let out = run_output(command, &description, timeout)?;
    if !out.status.success() {
        return Err(ffprobe_failure(&out, &source.path, false));
    }
    let json = String::from_utf8(out.stdout).map_err(|_| {
        ProbeError::new(
            ProbeErrorKind::InvalidMetadata,
            format!("ffprobe returned non-UTF-8 metadata for {description}"),
        )
    })?;
    serde_json::from_str::<serde_json::Value>(&json).map_err(|error| {
        ProbeError::new(
            ProbeErrorKind::InvalidMetadata,
            format!("ffprobe returned invalid metadata for {description}: {error}"),
        )
    })?;
    Ok(json)
}

/// Spell container tag keys the way the ffprobe-shaped tag parser expects.
fn tag_alias(key: &str) -> &str {
    match key {
        "TIT2" => "title",
        "TPE1" | "ARTIST" => "artist",
        "TALB" => "album",
        "TPE2" => "album_artist",
        "TRCK" => "track",
        "TPOS" => "disc",
        "TCON" | "GENRE" => "genre",
        "COMM" => "comment",
        "TDRC" | "TDAT" | "DATE" => "date",
        "TCOP" => "copyright",
        "TSSE" | "©too" => "encoder",
        other => other,
    }
}

fn open_local_media(path: &Path) -> Result<MediaFile, ProbeError> {
    let text = path.to_str().ok_or_else(|| {
        ProbeError::new(
            ProbeErrorKind::InvalidMedia,
            format!("media path {} is not valid UTF-8", path.display()),
        )
    })?;
    MediaFile::open(text).map_err(|error| {
        ProbeError::new(
            ProbeErrorKind::InvalidMedia,
            format!(
                "Rust demuxer could not read {}: {error}",
                source_display(path)
            ),
        )
    })
}

/// In-process local inspection: no ffprobe, no subprocess, no network.
fn probe_local_rust(source: &NormalizedSource) -> Result<MediaInfo, ProbeError> {
    check_local_file(&source.path)?;
    let media = open_local_media(&source.path)?;
    let mut info = MediaInfo {
        duration: media.duration_seconds().unwrap_or(0.0),
        ..MediaInfo::default()
    };
    for track in media.tracks() {
        let entry = TrackInfo {
            index: track.id,
            codec: track.codec.clone(),
            language: None,
            title: None,
        };
        match &track.kind {
            TrackKind::Video if !info.has_video => {
                info.has_video = true;
                info.width = track.width.unwrap_or(0) as u32;
                info.height = track.height.unwrap_or(0) as u32;
                info.rotation = media.rotation();
                // FFmpeg autorotates decoded frames; account for swapped dimensions.
                if info.rotation.rem_euclid(180) == 90 {
                    std::mem::swap(&mut info.width, &mut info.height);
                }
                info.video_codec = entry.codec.clone();
            }
            TrackKind::Audio => {
                info.has_audio = true;
                if info.audio_codec.is_empty() {
                    info.audio_codec = entry.codec.clone();
                }
                info.audio_tracks.push(entry);
            }
            TrackKind::Subtitle => info.subtitle_tracks.push(entry),
            _ => {}
        }
    }
    info.title = media.tags().iter().find_map(|(key, value)| {
        ["title", "©nam", "TIT2", "TITLE", "inam"]
            .iter()
            .any(|alias| key.eq_ignore_ascii_case(alias))
            .then(|| value.clone())
    });
    info.chapters = media
        .chapters()
        .iter()
        .map(|chapter| ChapterInfo {
            id: None,
            start: chapter.start,
            end: chapter.end.unwrap_or(info.duration),
            title: chapter.title.clone(),
        })
        .collect();
    info.chapters
        .sort_by(|left, right| left.start.total_cmp(&right.start));
    validate_streams(&info, &source.path)?;
    Ok(info)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceProtocol {
    Local,
    Http,
    Https,
    Ftp,
    Ftps,
    Sftp,
    Webdav,
    Webdavs,
    Rtsp,
    Rtsps,
    Rtmp,
    Rtmps,
    Rtp,
    Udp,
    Smb,
    Unc,
}

impl SourceProtocol {
    fn from_scheme(scheme: &str) -> Option<Self> {
        if scheme.eq_ignore_ascii_case("http") {
            Some(Self::Http)
        } else if scheme.eq_ignore_ascii_case("https") {
            Some(Self::Https)
        } else if scheme.eq_ignore_ascii_case("ftp") {
            Some(Self::Ftp)
        } else if scheme.eq_ignore_ascii_case("ftps") {
            Some(Self::Ftps)
        } else if scheme.eq_ignore_ascii_case("sftp") {
            Some(Self::Sftp)
        } else if scheme.eq_ignore_ascii_case("webdav") {
            Some(Self::Webdav)
        } else if scheme.eq_ignore_ascii_case("webdavs") {
            Some(Self::Webdavs)
        } else if let Some(protocol) = net_rtsp::Protocol::from_scheme(scheme) {
            Some(match protocol {
                net_rtsp::Protocol::Rtsp => Self::Rtsp,
                net_rtsp::Protocol::Rtsps => Self::Rtsps,
                net_rtsp::Protocol::Rtmp => Self::Rtmp,
                net_rtsp::Protocol::Rtmps => Self::Rtmps,
                net_rtsp::Protocol::Rtp => Self::Rtp,
                net_rtsp::Protocol::Udp => Self::Udp,
            })
        } else if scheme.eq_ignore_ascii_case("smb") {
            Some(Self::Smb)
        } else {
            None
        }
    }

    pub fn is_remote(self) -> bool {
        !matches!(self, Self::Local)
    }

    pub fn is_http_family(self) -> bool {
        matches!(
            self,
            Self::Http | Self::Https | Self::Webdav | Self::Webdavs
        )
    }

    pub fn allows_unknown_duration(self) -> bool {
        matches!(self, Self::Rtsp | Self::Rtsps | Self::Rtp | Self::Udp)
    }

    pub fn http_headers_arg(self, headers: &[(String, String)]) -> Option<String> {
        if self.is_http_family() {
            ffmpeg_headers_arg(headers)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NormalizedSource {
    pub path: PathBuf,
    pub protocol: SourceProtocol,
}

impl NormalizedSource {
    pub fn probe_timeout(&self) -> Duration {
        if self.protocol.is_remote() {
            URL_PROBE_TIMEOUT
        } else {
            PROBE_TIMEOUT
        }
    }
}

/// Classify a media source without touching the filesystem or network.
pub fn classify_source(path: &Path) -> SourceProtocol {
    let Some(text) = path.to_str() else {
        return SourceProtocol::Local;
    };
    if net_smb::is_unc_path(path) {
        return SourceProtocol::Unc;
    }
    text.split_once("://")
        .and_then(|(scheme, _)| SourceProtocol::from_scheme(scheme))
        .unwrap_or(SourceProtocol::Local)
}

/// True when a path is actually an HTTP(S) URL rather than another network source.
pub fn is_http_url(path: &Path) -> bool {
    matches!(
        classify_source(path),
        SourceProtocol::Http | SourceProtocol::Https
    )
}

pub(crate) fn normalize_source(path: &Path) -> Result<NormalizedSource, ProbeError> {
    let protocol = classify_source(path);
    let normalized = match protocol {
        SourceProtocol::Local => path.to_owned(),
        SourceProtocol::Http | SourceProtocol::Https => {
            let url = path.to_str().ok_or_else(|| {
                ProbeError::new(
                    ProbeErrorKind::InvalidMedia,
                    "HTTP media URL is not valid UTF-8",
                )
            })?;
            validate_http_url(url)?;
            path.to_owned()
        }
        SourceProtocol::Ftps => {
            return Err(ProbeError::new(
                ProbeErrorKind::Unsupported,
                "FTPS media URLs are unsupported: FFmpeg has no ftps protocol; use sftp:// or https://",
            ));
        }
        SourceProtocol::Ftp
        | SourceProtocol::Sftp
        | SourceProtocol::Webdav
        | SourceProtocol::Webdavs => {
            let url = path.to_str().ok_or_else(|| {
                ProbeError::new(
                    ProbeErrorKind::InvalidMedia,
                    "network media URL is not valid UTF-8",
                )
            })?;
            let parsed = net_webdav::NetUrl::parse(url)
                .map_err(|error| ProbeError::new(ProbeErrorKind::InvalidMedia, error))?;
            let ffmpeg_url = parsed
                .to_ffmpeg_url()
                .map_err(|message| ProbeError::new(ProbeErrorKind::Unsupported, message))?;
            PathBuf::from(ffmpeg_url)
        }
        SourceProtocol::Rtsp
        | SourceProtocol::Rtsps
        | SourceProtocol::Rtmp
        | SourceProtocol::Rtmps
        | SourceProtocol::Rtp
        | SourceProtocol::Udp => {
            let url = path.to_str().ok_or_else(|| {
                ProbeError::new(
                    ProbeErrorKind::InvalidMedia,
                    "network media URL is not valid UTF-8",
                )
            })?;
            net_rtsp::NetUrl::parse(url).map_err(|error| {
                ProbeError::new(ProbeErrorKind::InvalidMedia, error.to_string())
            })?;
            path.to_owned()
        }
        SourceProtocol::Smb | SourceProtocol::Unc => net_smb::normalize(path)
            .map_err(|error| ProbeError::new(ProbeErrorKind::InvalidMedia, error.to_string()))?,
    };
    let protocol = match protocol {
        SourceProtocol::Webdav => SourceProtocol::Http,
        SourceProtocol::Webdavs => SourceProtocol::Https,
        SourceProtocol::Smb | SourceProtocol::Unc => SourceProtocol::Unc,
        other => other,
    };
    Ok(NormalizedSource {
        path: normalized,
        protocol,
    })
}

/// Local paths are shown verbatim; remote sources never expose userinfo, paths or tokens.
pub(crate) fn source_display(path: &Path) -> String {
    match classify_source(path) {
        SourceProtocol::Smb | SourceProtocol::Unc => net_smb::display_source(path),
        protocol if protocol.is_remote() => path
            .to_str()
            .map(redact_url)
            .unwrap_or_else(|| INVALID_MEDIA_URL.to_owned()),
        _ => path.display().to_string(),
    }
}

/// Stable settings key that never contains remote userinfo, paths, queries or fragments.
pub(crate) fn source_key(path: &Path) -> String {
    if classify_source(path).is_remote() {
        source_display(path)
    } else {
        path.to_string_lossy().into_owned()
    }
}

/// Session entries must remain playable after restart, so omit URLs carrying credentials or tokens.
pub(crate) fn session_source(path: &Path) -> Option<String> {
    let protocol = classify_source(path);
    if !protocol.is_remote() {
        return Some(path.to_string_lossy().into_owned());
    }
    let text = path.to_str()?;
    if protocol == SourceProtocol::Unc {
        let rest = &text[2..];
        let authority_end = rest.find(['/', '\\']).unwrap_or(rest.len());
        return (!rest[..authority_end].contains('@')
            && !rest[authority_end..].contains(['?', '#']))
        .then(|| text.to_owned());
    }
    let (_, rest) = text.split_once("://")?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    (!rest[..authority_end].contains('@') && !rest[authority_end..].contains(['?', '#']))
        .then(|| text.to_owned())
}

/// Remove userinfo, path, query and fragment from a supported network URL.
pub(crate) fn redact_url(url: &str) -> String {
    let Some((scheme, _)) = url.split_once("://") else {
        return INVALID_MEDIA_URL.to_owned();
    };
    let Some(protocol) = SourceProtocol::from_scheme(scheme) else {
        return INVALID_MEDIA_URL.to_owned();
    };
    match protocol {
        SourceProtocol::Http | SourceProtocol::Https => {
            if validate_http_url(url).is_err() {
                return INVALID_MEDIA_URL.to_owned();
            }
            let rest = url.split_once("://").expect("checked scheme").1;
            let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            let authority = &rest[..authority_end];
            let host = authority
                .rsplit_once('@')
                .map_or(authority, |(_, host)| host);
            let sensitive_suffix = if rest[authority_end..].contains(['?', '#']) {
                "?<redacted>"
            } else {
                ""
            };
            format!(
                "{}://{host}/…{sensitive_suffix}",
                scheme.to_ascii_lowercase()
            )
        }
        SourceProtocol::Ftp
        | SourceProtocol::Ftps
        | SourceProtocol::Sftp
        | SourceProtocol::Webdav
        | SourceProtocol::Webdavs => net_webdav::NetUrl::parse(url)
            .map(|parsed| parsed.safe_display())
            .unwrap_or_else(|_| INVALID_MEDIA_URL.to_owned()),
        SourceProtocol::Rtsp
        | SourceProtocol::Rtsps
        | SourceProtocol::Rtmp
        | SourceProtocol::Rtmps
        | SourceProtocol::Rtp
        | SourceProtocol::Udp => net_rtsp::NetUrl::parse(url)
            .map(|parsed| parsed.redacted())
            .unwrap_or_else(|_| INVALID_MEDIA_URL.to_owned()),
        SourceProtocol::Smb => {
            let display = net_smb::display_source(Path::new(url));
            if display.starts_with("<invalid") {
                INVALID_MEDIA_URL.to_owned()
            } else {
                display
            }
        }
        SourceProtocol::Local | SourceProtocol::Unc => INVALID_MEDIA_URL.to_owned(),
    }
}

const INVALID_MEDIA_URL: &str = "<invalid media URL>";

const NET_URL_PREFIXES: [&[u8]; 14] = [
    b"http://",
    b"https://",
    b"ftp://",
    b"ftps://",
    b"sftp://",
    b"webdav://",
    b"webdavs://",
    b"rtsp://",
    b"rtsps://",
    b"rtmp://",
    b"rtmps://",
    b"rtp://",
    b"udp://",
    b"smb://",
];

/// Scrub network URLs from third-party diagnostics before they reach logs or `Engine::error`.
/// Borrows untouched text so the common no-URL case allocates nothing.
pub(crate) fn redact_urls_in_text(text: &str) -> Cow<'_, str> {
    if next_url_offset(text).is_none() {
        return Cow::Borrowed(text);
    }
    let mut cursor = 0;
    let mut output = String::with_capacity(text.len());
    while let Some(relative) = next_url_offset(&text[cursor..]) {
        let start = cursor + relative;
        output.push_str(&text[cursor..start]);
        let rest = &text[start..];
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        output.push_str(&redact_url(&rest[..end]));
        cursor = start + end;
    }
    output.push_str(&text[cursor..]);
    Cow::Owned(output)
}

fn next_url_offset(text: &str) -> Option<usize> {
    NET_URL_PREFIXES
        .iter()
        .filter_map(|prefix| {
            text.as_bytes()
                .windows(prefix.len())
                .position(|window| window.eq_ignore_ascii_case(prefix))
        })
        .min()
}

fn validate_http_url(url: &str) -> Result<(), ProbeError> {
    if url.is_empty()
        || url.len() > 16 * 1024
        || url.chars().any(|ch| ch.is_control() || ch.is_whitespace())
        || url.contains('\\')
    {
        return Err(ProbeError::new(
            ProbeErrorKind::InvalidMedia,
            "invalid HTTP media URL: use one http(s) URL without whitespace, control characters, or backslashes",
        ));
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(ProbeError::new(
            ProbeErrorKind::InvalidMedia,
            "invalid media URL: expected http:// or https://",
        ));
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(ProbeError::new(
            ProbeErrorKind::InvalidMedia,
            "unsupported media URL: only http:// and https:// are supported",
        ));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = match authority.rsplit_once('@') {
        Some((userinfo, host_port)) => {
            if userinfo.is_empty() || userinfo.contains('@') || !valid_percent_encoding(userinfo) {
                return Err(ProbeError::new(
                    ProbeErrorKind::InvalidMedia,
                    "invalid HTTP media URL: malformed userinfo",
                ));
            }
            host_port
        }
        None => authority,
    };
    if !valid_http_host_port(host_port) || !valid_percent_encoding(rest) {
        return Err(ProbeError::new(
            ProbeErrorKind::InvalidMedia,
            "invalid HTTP media URL: malformed host, port, path, query, or fragment",
        ));
    }
    Ok(())
}

fn valid_http_host_port(host_port: &str) -> bool {
    if let Some(rest) = host_port.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return false;
        };
        let host = &rest[..end];
        let (address, zone) = host.split_once("%25").unwrap_or((host, ""));
        let valid_zone = zone.is_empty()
            || (zone.len() <= 64
                && zone
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._~-".contains(&byte)));
        if !valid_zone || address.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        let tail = &rest[end + 1..];
        return tail.is_empty() || tail.strip_prefix(':').is_some_and(valid_port);
    }
    if host_port.matches(':').count() > 1 {
        return false;
    }
    let (host, port) = match host_port.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (host_port, None),
    };
    !host.is_empty() && !host.contains(['[', ']', '@']) && port.is_none_or(valid_port)
}

fn valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|port| port != 0)
}

fn valid_percent_encoding(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let Some([high, low]) = bytes.get(index + 1..index + 3) else {
                return false;
            };
            let (Some(high), Some(low)) = (
                char::from(*high).to_digit(16),
                char::from(*low).to_digit(16),
            ) else {
                return false;
            };
            let value = (high << 4) | low;
            if value < 0x20 || value == 0x7f {
                return false;
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    true
}

pub(crate) fn validate_http_headers(headers: &[(String, String)]) -> Result<(), ProbeError> {
    if headers.len() > MAX_HTTP_HEADERS {
        return Err(ProbeError::new(
            ProbeErrorKind::Unsupported,
            format!("at most {MAX_HTTP_HEADERS} HTTP headers are supported"),
        ));
    }
    let mut total = 0usize;
    for (name, value) in headers {
        if name.is_empty()
            || name.len() > MAX_HEADER_NAME
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
        {
            return Err(ProbeError::new(
                ProbeErrorKind::Unsupported,
                "invalid HTTP header name: use a short HTTP token without spaces or control characters",
            ));
        }
        if value.len() > MAX_HEADER_VALUE
            || value
                .bytes()
                .any(|byte| (byte < 0x20 && byte != b'\t') || byte == 0x7f)
        {
            return Err(ProbeError::new(
                ProbeErrorKind::Unsupported,
                "invalid HTTP header value: remove CR/LF and other control characters",
            ));
        }
        total = total.saturating_add(name.len() + value.len() + 4);
    }
    if total > MAX_HEADER_BLOCK {
        return Err(ProbeError::new(
            ProbeErrorKind::Unsupported,
            format!("HTTP headers exceed the {MAX_HEADER_BLOCK}-byte limit"),
        ));
    }
    Ok(())
}

/// Build FFmpeg's single `-headers` argument. Call `validate_http_headers` first.
pub(crate) fn ffmpeg_headers_arg(headers: &[(String, String)]) -> Option<String> {
    if headers.is_empty() {
        return None;
    }
    let mut block = String::new();
    for (name, value) in headers {
        block.push_str(name);
        block.push_str(": ");
        block.push_str(value);
        block.push_str("\r\n");
    }
    Some(block)
}

pub fn probe(path: &Path) -> MediaInfo {
    probe_checked(path).unwrap_or_default()
}

pub(crate) fn probe_checked(path: &Path) -> Result<MediaInfo, ProbeError> {
    let source = normalize_source(path)?;
    if !source.protocol.is_remote() {
        return match probe_local_rust(&source) {
            Ok(info) => Ok(info),
            // Named gap: never report a silent zero duration for a container
            // the Rust demuxer cannot read when FFmpeg is available.
            Err(_) if ffmpeg_available() => {
                crate::diag::warn(format_args!("local probe fallback: {LOCAL_FFMPEG_GAP}"));
                probe_checked_ffprobe(&source, &[])
            }
            Err(error) => Err(error),
        };
    }
    probe_checked_ffprobe(&source, &[])
}

/// ffprobe-backed inspection for the FFmpeg playback path only: remote URLs and
/// explicit local opt-outs/named gaps. Local callers use `probe_checked`.
pub(crate) fn probe_checked_ffprobe(
    source: &NormalizedSource,
    http_headers: &[(String, String)],
) -> Result<MediaInfo, ProbeError> {
    let path = &source.path;
    let remote = source.protocol.is_remote();
    if source.protocol.is_http_family() {
        validate_http_headers(http_headers)?;
    } else if !remote {
        check_local_file(path).map_err(|error| ProbeError {
            kind: error.kind,
            message: format!("ffprobe {}", error.message),
        })?;
    }

    let description = format!("ffprobe for {}", source_display(path));
    let mut command = ffprobe_command();
    if let Some(headers) = source.protocol.http_headers_arg(http_headers) {
        command.args(["-headers", &headers]);
    }
    if source.protocol.is_http_family() {
        command.args(["-rw_timeout", "15000000"]);
    }
    command.arg(path);
    let out = run_output(command, &description, source.probe_timeout())?;
    if !out.status.success() {
        return Err(ffprobe_failure(&out, path, remote));
    }
    let json = serde_json::from_slice::<serde_json::Value>(&out.stdout).map_err(|e| {
        ProbeError::new(
            ProbeErrorKind::InvalidMetadata,
            format!(
                "ffprobe returned invalid metadata for {}: {e}",
                source_display(path)
            ),
        )
    })?;
    let info = parse_probe(json);
    validate_streams(&info, path)?;
    Ok(info)
}

fn check_local_file(path: &Path) -> Result<(), ProbeError> {
    let metadata = fs::metadata(path).map_err(|error| {
        ProbeError::new(
            ProbeErrorKind::Io,
            format!("cannot access media file {}: {error}", path.display()),
        )
    })?;
    if !metadata.is_file() {
        return Err(ProbeError::new(
            ProbeErrorKind::Io,
            format!("media path {} is not a regular file", path.display()),
        ));
    }
    Ok(())
}

fn ffprobe_command() -> Command {
    let mut command = Command::new(ffprobe_path());
    command.args([
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
        "-show_chapters",
    ]);
    command
}

fn ffprobe_failure(out: &Output, path: &Path, remote: bool) -> ProbeError {
    let stderr_text = String::from_utf8_lossy(&out.stderr);
    let diagnostic = redact_urls_in_text(&stderr_text);
    let detail = brief_detail(&diagnostic);
    let kind = if remote {
        classify_remote_failure(detail)
    } else {
        classify_local_failure(detail)
    };
    let hint = remote_error_hint(kind);
    ProbeError::new(
        kind,
        if detail.is_empty() {
            format!(
                "ffprobe could not read {} (exit status {}). {hint}",
                source_display(path),
                out.status
            )
        } else {
            format!(
                "ffprobe could not read {}: {detail}. {hint}",
                source_display(path)
            )
        },
    )
}

fn classify_local_failure(detail: &str) -> ProbeErrorKind {
    let lower = detail.to_ascii_lowercase();
    if lower.contains("permission denied") || lower.contains("access is denied") {
        ProbeErrorKind::Io
    } else if lower.contains("unknown decoder") || lower.contains("unsupported codec") {
        ProbeErrorKind::Unsupported
    } else {
        ProbeErrorKind::InvalidMedia
    }
}

fn classify_remote_failure(detail: &str) -> ProbeErrorKind {
    let lower = detail.to_ascii_lowercase();
    if lower.contains("403") || lower.contains("forbidden") {
        ProbeErrorKind::HttpForbidden
    } else if lower.contains("404") || lower.contains("not found") {
        ProbeErrorKind::HttpNotFound
    } else if lower.contains("tls")
        || lower.contains("ssl")
        || lower.contains("certificate")
        || lower.contains("handshake")
    {
        ProbeErrorKind::Tls
    } else if lower.contains("timed out") || lower.contains("timeout") {
        ProbeErrorKind::Timeout
    } else if lower.contains("could not resolve")
        || lower.contains("failed to resolve")
        || lower.contains("name or service not known")
        || lower.contains("network is unreachable")
        || lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("server returned 401")
        || lower.contains("http error 401")
    {
        ProbeErrorKind::Network
    } else {
        ProbeErrorKind::InvalidMedia
    }
}

fn remote_error_hint(kind: ProbeErrorKind) -> &'static str {
    match kind {
        ProbeErrorKind::HttpForbidden => {
            "the resolved URL expired or access was denied; re-resolve the URL/quality and retry"
        }
        ProbeErrorKind::HttpNotFound => {
            "the media URL no longer exists; re-resolve the URL/quality and retry"
        }
        ProbeErrorKind::Network => "check DNS, network access, and any required HTTP headers",
        ProbeErrorKind::Tls => "check the system clock and TLS certificate/trust store",
        ProbeErrorKind::Timeout => "check the network/media server and retry",
        _ => "check the media URL and try again",
    }
}

fn validate_streams(info: &MediaInfo, path: &Path) -> Result<(), ProbeError> {
    if !info.has_audio && !info.has_video {
        return Err(ProbeError::new(
            ProbeErrorKind::NoStreams,
            format!(
                "no audio or video streams found in {}; the file may be corrupt or contain only subtitles/data",
                source_display(path)
            ),
        ));
    }
    if info.has_video {
        if info.width == 0 || info.height == 0 {
            return Err(ProbeError::new(
                ProbeErrorKind::VideoGeometry,
                format!(
                    "no valid video dimensions were reported for {} (got {}x{})",
                    source_display(path),
                    info.width,
                    info.height
                ),
            ));
        }
        if info.video_codec.is_empty() {
            return Err(ProbeError::new(
                ProbeErrorKind::Unsupported,
                format!("no video codec was reported for {}", source_display(path)),
            ));
        }
        if !matches!(info.rotation.rem_euclid(360), 0 | 90 | 180 | 270) {
            return Err(ProbeError::new(
                ProbeErrorKind::Unsupported,
                format!(
                    "unsupported video rotation {}° in {}; rotate the file in quarters or re-encode it",
                    info.rotation,
                    source_display(path)
                ),
            ));
        }
    }
    if info.has_audio && info.audio_codec.is_empty() {
        return Err(ProbeError::new(
            ProbeErrorKind::Unsupported,
            format!("no audio codec was reported for {}", source_display(path)),
        ));
    }
    Ok(())
}

fn parse_probe(json: serde_json::Value) -> MediaInfo {
    let mut info = MediaInfo::default();
    let mut stream_duration: f64 = 0.0;

    if let Some(fmt) = json.get("format") {
        info.duration = parse_duration(fmt.get("duration")).unwrap_or(0.0);
        info.title = fmt
            .get("tags")
            .and_then(|t| t.get("title").or_else(|| t.get("TITLE")))
            .and_then(|t| t.as_str())
            .map(str::to_owned);
    }

    if let Some(streams) = json.get("streams").and_then(|s| s.as_array()) {
        for s in streams {
            let kind = s.get("codec_type").and_then(|k| k.as_str()).unwrap_or("");
            let track = TrackInfo {
                index: s
                    .get("index")
                    .and_then(|i| i.as_u64())
                    .and_then(|i| u32::try_from(i).ok())
                    .unwrap_or(0),
                codec: s
                    .get("codec_name")
                    .and_then(|c| c.as_str())
                    .unwrap_or("")
                    .to_owned(),
                language: s
                    .get("tags")
                    .and_then(|t| t.get("language").or_else(|| t.get("LANGUAGE")))
                    .and_then(|l| l.as_str())
                    .map(str::to_owned),
                title: s
                    .get("tags")
                    .and_then(|t| t.get("title"))
                    .and_then(|t| t.as_str())
                    .map(str::to_owned),
            };
            match kind {
                "video" if !info.has_video => {
                    info.has_video = true;
                    info.width = s
                        .get("width")
                        .and_then(|w| w.as_u64())
                        .and_then(|w| u32::try_from(w).ok())
                        .unwrap_or(0);
                    info.height = s
                        .get("height")
                        .and_then(|h| h.as_u64())
                        .and_then(|h| u32::try_from(h).ok())
                        .unwrap_or(0);
                    info.video_codec = track.codec.clone();
                    info.rotation = stream_rotation(s);
                    // FFmpeg autorotates decoded frames; account for swapped dimensions.
                    if info.rotation.rem_euclid(180) == 90 {
                        std::mem::swap(&mut info.width, &mut info.height);
                    }
                    info.fps = parse_fps(
                        s.get("avg_frame_rate")
                            .and_then(|f| f.as_str())
                            .unwrap_or("0/0"),
                    )
                    .or_else(|| {
                        parse_fps(
                            s.get("r_frame_rate")
                                .and_then(|f| f.as_str())
                                .unwrap_or("0/0"),
                        )
                    })
                    .unwrap_or(0.0);
                    stream_duration =
                        stream_duration.max(parse_duration(s.get("duration")).unwrap_or(0.0));
                }
                "audio" => {
                    info.has_audio = true;
                    if info.audio_codec.is_empty() {
                        info.audio_codec = track.codec.clone();
                    }
                    info.audio_tracks.push(track);
                    stream_duration =
                        stream_duration.max(parse_duration(s.get("duration")).unwrap_or(0.0));
                }
                "subtitle" => info.subtitle_tracks.push(track),
                _ => {}
            }
        }
    }
    if info.duration == 0.0 {
        info.duration = stream_duration;
    }
    if let Some(chapters) = json.get("chapters").and_then(|value| value.as_array()) {
        for chapter in chapters {
            if let Some(chapter) = parse_chapter(chapter) {
                info.chapters.push(chapter);
            }
        }
        info.chapters
            .sort_by(|left, right| left.start.total_cmp(&right.start));
    }
    info
}

fn parse_chapter(chapter: &serde_json::Value) -> Option<ChapterInfo> {
    let time_base = parse_time_base(chapter.get("time_base")?)?;
    let start = chapter_time(chapter.get("start")?, time_base)?;
    let end = chapter_time(chapter.get("end")?, time_base)?;
    if end <= start {
        return None;
    }
    Some(ChapterInfo {
        id: chapter.get("id").and_then(|id| id.as_i64()),
        start,
        end,
        title: chapter
            .get("tags")
            .and_then(|tags| tags.get("title").or_else(|| tags.get("TITLE")))
            .and_then(|title| title.as_str())
            .map(str::to_owned),
    })
}

fn parse_time_base(value: &serde_json::Value) -> Option<f64> {
    let (numerator, denominator) = value.as_str()?.split_once('/')?;
    let numerator = numerator.parse::<f64>().ok()?;
    let denominator = denominator.parse::<f64>().ok()?;
    if !numerator.is_finite() || !denominator.is_finite() || numerator <= 0.0 || denominator <= 0.0
    {
        return None;
    }
    let time_base = numerator / denominator;
    time_base.is_finite().then_some(time_base)
}

fn chapter_time(value: &serde_json::Value, time_base: f64) -> Option<f64> {
    let ticks = value
        .as_f64()
        .or_else(|| value.as_str().and_then(|ticks| ticks.parse().ok()))?;
    let seconds = ticks * time_base;
    (seconds.is_finite() && seconds >= 0.0).then_some(seconds)
}

fn stream_rotation(stream: &serde_json::Value) -> i32 {
    stream
        .get("side_data_list")
        .and_then(|l| l.as_array())
        .and_then(|l| l.iter().find_map(|d| d.get("rotation")))
        .and_then(parse_rotation)
        .unwrap_or(0)
}

fn parse_rotation(value: &serde_json::Value) -> Option<i32> {
    value
        .as_i64()
        .and_then(|v| i32::try_from(v).ok())
        .or_else(|| {
            value
                .as_str()
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v >= i32::MIN as f64 && *v <= i32::MAX as f64)
                .map(|v| v as i32)
        })
}

fn parse_duration(value: Option<&serde_json::Value>) -> Option<f64> {
    let duration = value?
        .as_f64()
        .or_else(|| value?.as_str().and_then(|s| s.parse().ok()))?;
    (duration.is_finite() && duration >= 0.0).then_some(duration)
}

fn parse_fps(s: &str) -> Option<f64> {
    let (n, d) = s.split_once('/')?;
    let (n, d): (f64, f64) = (n.parse().ok()?, d.parse().ok()?);
    if d == 0.0 || !d.is_finite() || !n.is_finite() {
        return None;
    }
    let fps = n / d;
    (fps.is_finite() && fps > 0.0).then_some(fps)
}

pub(crate) fn ffprobe_path() -> PathBuf {
    let ffmpeg = ffmpeg_path();
    let sibling = ffmpeg.with_file_name(if cfg!(windows) {
        "ffprobe.exe"
    } else {
        "ffprobe"
    });
    if ffmpeg.is_file() && sibling.is_file() {
        return sibling;
    }
    PathBuf::from("ffprobe")
}

pub(crate) fn ffmpeg_path() -> PathBuf {
    ffmpeg_sidecar::paths::ffmpeg_path()
}

pub(crate) fn check_ffmpeg() -> Result<(), ProbeError> {
    match ffmpeg_status() {
        Ok(()) => Ok(()),
        Err(error) => Err((**error).clone()),
    }
}

pub(crate) fn ffmpeg_available() -> bool {
    ffmpeg_status().is_ok()
}

fn ffmpeg_status() -> &'static Result<(), Arc<ProbeError>> {
    FFMPEG_STATUS.get_or_init(|| check_ffmpeg_uncached().map_err(Arc::new))
}

fn check_ffmpeg_uncached() -> Result<(), ProbeError> {
    for (label, path) in [("FFmpeg", ffmpeg_path()), ("ffprobe", ffprobe_path())] {
        let description = format!("{label} executable '{}' during -version", path.display());
        let mut command = Command::new(&path);
        command.arg("-version");
        let out = run_output(command, &description, VERSION_TIMEOUT)?;
        if !out.status.success() {
            return Err(ProbeError::new(
                ProbeErrorKind::Dependency,
                format!(
                    "{label} executable '{}' failed its -version check (exit status {}); reinstall FFmpeg",
                    source_display(&path), out.status
                ),
            ));
        }
    }
    Ok(())
}

pub(crate) fn run_output(
    mut command: Command,
    description: &str,
    timeout: Duration,
) -> Result<Output, ProbeError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn().map_err(|e| spawn_error(description, e))?;
    let Some(stdout) = child.stdout.take() else {
        terminate(child);
        return Err(ProbeError::new(
            ProbeErrorKind::Io,
            format!("could not capture stdout from {description}"),
        ));
    };
    let Some(stderr) = child.stderr.take() else {
        terminate(child);
        return Err(ProbeError::new(
            ProbeErrorKind::Io,
            format!("could not capture stderr from {description}"),
        ));
    };

    let (stdout_tx, stdout_rx) = sync_channel(1);
    let stdout_worker = thread::Builder::new()
        .name("nova-tool-stdout".into())
        .spawn(move || {
            let (data, truncated) = read_capped(stdout, MAX_TOOL_OUTPUT);
            let _ = stdout_tx.send((data, truncated));
        });
    if let Err(e) = stdout_worker {
        drop(stderr);
        terminate(child);
        return Err(ProbeError::new(
            ProbeErrorKind::Io,
            format!("could not monitor {description}: {e}"),
        ));
    }

    let (stderr_tx, stderr_rx) = sync_channel(1);
    let stderr_worker = thread::Builder::new()
        .name("nova-tool-stderr".into())
        .spawn(move || {
            let (data, truncated) = read_capped(stderr, MAX_TOOL_OUTPUT);
            let _ = stderr_tx.send((data, truncated));
        });
    if let Err(e) = stderr_worker {
        terminate(child);
        let _ = stdout_rx.recv_timeout(Duration::from_secs(1));
        return Err(ProbeError::new(
            ProbeErrorKind::Io,
            format!("could not monitor {description}: {e}"),
        ));
    }

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    terminate(child);
                    let _ = stdout_rx.recv_timeout(Duration::from_secs(1));
                    let _ = stderr_rx.recv_timeout(Duration::from_secs(1));
                    return Err(ProbeError::new(
                        ProbeErrorKind::Timeout,
                        format!("{description} timed out after {:.1}s; check the FFmpeg installation or media source", timeout.as_secs_f64()),
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                terminate(child);
                return Err(ProbeError::new(
                    ProbeErrorKind::Io,
                    format!("could not wait for {description}: {e}"),
                ));
            }
        }
    };
    let stdout = stdout_rx
        .recv_timeout(Duration::from_secs(1))
        .map_err(|_| {
            ProbeError::new(
                ProbeErrorKind::Timeout,
                format!("stdout from {description} did not close"),
            )
        })?;
    let stderr = stderr_rx
        .recv_timeout(Duration::from_secs(1))
        .map_err(|_| {
            ProbeError::new(
                ProbeErrorKind::Timeout,
                format!("stderr from {description} did not close"),
            )
        })?;
    Ok(Output {
        status,
        stdout: stdout.0,
        stderr: stderr.0,
    })
}

fn read_capped(mut reader: impl Read, limit: usize) -> (Vec<u8>, bool) {
    let mut data = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if data.len() < limit {
                    let take = n.min(limit - data.len());
                    data.extend_from_slice(&chunk[..take]);
                } else {
                    truncated = true;
                }
            }
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    (data, truncated)
}

fn spawn_error(description: &str, error: io::Error) -> ProbeError {
    let lower = error.to_string().to_ascii_lowercase();
    let not_executable = error.raw_os_error() == Some(193)
        || lower.contains("not executable")
        || lower.contains("permission denied")
        || lower.contains("access is denied");
    let kind = if error.kind() == io::ErrorKind::NotFound || not_executable {
        ProbeErrorKind::Dependency
    } else {
        ProbeErrorKind::Spawn
    };
    let hint = if error.kind() == io::ErrorKind::NotFound {
        "install FFmpeg (including ffprobe)"
    } else if not_executable {
        "check that the file is a valid executable and that Nova has permission to run it"
    } else {
        "check the FFmpeg installation and file permissions"
    };
    ProbeError::new(
        kind,
        format!("could not start {description}: {error}; {hint}"),
    )
}

fn brief_detail(detail: &str) -> &str {
    let detail = detail.trim();
    let end = detail.floor_char_boundary(detail.len().min(4096));
    &detail[..end]
}

fn terminate(mut child: std::process::Child) {
    let _ = child.kill();
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(None) => {
                // Reap off the UI thread if a broken platform/process ignores kill.
                let _ = thread::Builder::new()
                    .name("nova-tool-reaper".into())
                    .spawn(move || {
                        let _ = child.kill();
                        let _ = child.wait();
                    });
                return;
            }
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        classify_remote_failure, classify_source, normalize_source, parse_probe, redact_url,
        redact_urls_in_text, run_output, session_source, source_display, source_key,
        validate_http_headers, validate_streams, ChapterInfo, MediaInfo, ProbeErrorKind,
        SourceProtocol, PROBE_TIMEOUT, URL_PROBE_TIMEOUT,
    };
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    #[test]
    fn rotation_swaps_dimensions() {
        let info = parse_probe(json!({
            "streams": [{
                "index": 0,
                "codec_type": "video",
                "codec_name": "h264",
                "width": 1920,
                "height": 1080,
                "avg_frame_rate": "30000/1001",
                "side_data_list": [{ "rotation": -90 }]
            }]
        }));
        assert_eq!((info.width, info.height), (1080, 1920));
        assert_eq!(info.rotation, -90);
        assert!(info.fps > 29.9 && info.fps < 30.0);
    }

    #[test]
    fn multiple_streams_keep_first_video_and_all_audio_tracks() {
        let info = parse_probe(json!({
            "format": { "duration": "N/A" },
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "h264", "width": 640, "height": 360, "duration": "2.5" },
                { "index": 1, "codec_type": "audio", "codec_name": "aac", "tags": { "language": "eng" } },
                { "index": 2, "codec_type": "audio", "codec_name": "ac3", "duration": "3.0" },
                { "index": 3, "codec_type": "subtitle", "codec_name": "subrip" }
            ]
        }));
        assert_eq!(info.duration, 3.0);
        assert_eq!(info.video_codec, "h264");
        assert_eq!(info.audio_codec, "aac");
        assert_eq!(info.audio_tracks.len(), 2);
        assert_eq!(info.audio_tracks[1].index, 2);
        assert_eq!(info.subtitle_tracks.len(), 1);
    }

    #[test]
    fn chapters_use_time_bases_and_skip_malformed_entries() {
        let info = parse_probe(json!({
            "chapters": [
                {
                    "id": 4,
                    "time_base": "1/1000",
                    "start": 1500,
                    "end": 2500,
                    "tags": { "title": "Second" }
                },
                { "id": 3, "time_base": "1/1000", "start": 2500, "end": 2000 },
                { "id": 2, "time_base": "1/0", "start": 0, "end": 1000 },
                { "id": 1, "time_base": "1/10", "start": 0, "end": 10, "tags": { "TITLE": "First" } }
            ]
        }));
        assert_eq!(info.chapters.len(), 2);
        assert_eq!(info.chapters[0].id, Some(1));
        assert_eq!(info.chapters[0].title.as_deref(), Some("First"));
        assert_eq!(info.chapters[0].start, 0.0);
        assert_eq!(info.chapters[0].end, 1.0);
        assert_eq!(info.chapters[1].start, 1.5);
        assert_eq!(info.chapters[1].end, 2.5);
    }

    #[test]
    fn chapter_lookup_handles_boundaries_overlaps_and_navigation() {
        let info = MediaInfo {
            chapters: vec![
                ChapterInfo {
                    id: Some(0),
                    start: 0.0,
                    end: 10.0,
                    title: Some("Long".into()),
                },
                ChapterInfo {
                    id: Some(1),
                    start: 2.0,
                    end: 3.0,
                    title: Some("Short".into()),
                },
                ChapterInfo {
                    id: Some(2),
                    start: 4.0,
                    end: 5.0,
                    title: Some("Middle".into()),
                },
            ],
            ..MediaInfo::default()
        };
        assert_eq!(info.chapter_at(1.0).map(|(index, _)| index), Some(0));
        assert_eq!(info.chapter_at(2.5).map(|(index, _)| index), Some(1));
        assert_eq!(info.chapter_at(3.5).map(|(index, _)| index), Some(0));
        assert_eq!(info.chapter_at(10.0), None);
        assert_eq!(info.next_chapter(1.0).map(|(index, _)| index), Some(1));
        assert_eq!(info.next_chapter(2.0).map(|(index, _)| index), Some(2));
        assert_eq!(info.next_chapter(5.0), None);
        assert_eq!(info.previous_chapter(2.0).map(|(index, _)| index), Some(0));
        assert_eq!(info.previous_chapter(4.0).map(|(index, _)| index), Some(1));
        assert_eq!(info.previous_chapter(4.5).map(|(index, _)| index), Some(1));
        assert_eq!(info.previous_chapter(5.5).map(|(index, _)| index), Some(1));
        assert_eq!(info.previous_chapter(0.5), None);
        assert_eq!(info.previous_chapter(0.0), None);
        assert_eq!(info.chapter_at(f64::NAN), None);
        assert_eq!(info.next_chapter(f64::INFINITY), None);
        assert_eq!(info.previous_chapter(f64::NEG_INFINITY), None);
        assert_eq!(MediaInfo::default().chapter_at(0.0), None);
    }

    #[test]
    fn invalid_duration_and_average_fps_fall_back_safely() {
        let info = parse_probe(json!({
            "format": { "duration": "NaN" },
            "streams": [{
                "index": 0,
                "codec_type": "video",
                "width": 32,
                "height": 24,
                "avg_frame_rate": "0/0",
                "r_frame_rate": "25/1"
            }]
        }));
        assert_eq!(info.duration, 0.0);
        assert_eq!(info.fps, 25.0);
    }

    #[test]
    fn subtitle_only_and_invalid_geometry_are_rejected() {
        let subtitles = parse_probe(json!({
            "streams": [{ "index": 0, "codec_type": "subtitle", "codec_name": "subrip" }]
        }));
        let error =
            validate_streams(&subtitles, std::path::Path::new("only.srt")).expect_err("no streams");
        assert_eq!(error.kind, ProbeErrorKind::NoStreams);

        let video = parse_probe(json!({
            "streams": [{ "index": 0, "codec_type": "video", "codec_name": "h264", "width": 0, "height": 24 }]
        }));
        let error =
            validate_streams(&video, std::path::Path::new("broken.mp4")).expect_err("bad geometry");
        assert_eq!(error.kind, ProbeErrorKind::VideoGeometry);
    }

    #[test]
    fn tool_timeout_kills_and_reaps_the_child() {
        if std::env::var_os("NOVA_TEST_HANGING_TOOL").is_some() {
            std::thread::sleep(std::time::Duration::from_secs(60));
            return;
        }
        let mut command = Command::new(std::env::current_exe().expect("test executable"));
        command.args([
            "--exact",
            "probe::tests::tool_timeout_kills_and_reaps_the_child",
            "--nocapture",
        ]);
        command.env("NOVA_TEST_HANGING_TOOL", "1");
        let error = run_output(
            command,
            "hanging test tool",
            std::time::Duration::from_millis(100),
        )
        .expect_err("hanging tool must time out");
        assert_eq!(error.kind, ProbeErrorKind::Timeout);
        assert!(error.message.contains("0.1s"));
    }

    #[test]
    fn remote_failures_are_classified_with_actionable_categories() {
        assert_eq!(
            classify_remote_failure("HTTP error 403 Forbidden"),
            ProbeErrorKind::HttpForbidden
        );
        assert_eq!(
            classify_remote_failure("Server returned 404 Not Found"),
            ProbeErrorKind::HttpNotFound
        );
        assert_eq!(
            classify_remote_failure("Could not resolve hostname media.invalid"),
            ProbeErrorKind::Network
        );
        assert_eq!(
            classify_remote_failure("Connection timed out"),
            ProbeErrorKind::Timeout
        );
        assert_eq!(
            classify_remote_failure("TLS certificate verify failed"),
            ProbeErrorKind::Tls
        );
    }

    #[test]
    fn classifies_and_normalizes_supported_sources() {
        let cases = [
            (
                "media.mp4",
                SourceProtocol::Local,
                "media.mp4",
                SourceProtocol::Local,
            ),
            (
                "HTTP://user:pass@example.test/a.mp4?token=x",
                SourceProtocol::Http,
                "HTTP://user:pass@example.test/a.mp4?token=x",
                SourceProtocol::Http,
            ),
            (
                "WEBDAV://user:pass@example.test/a.mp4?token=x",
                SourceProtocol::Webdav,
                "http://user:pass@example.test/a.mp4?token=x",
                SourceProtocol::Http,
            ),
            (
                "WEBDAVS://example.test/a.mp4",
                SourceProtocol::Webdavs,
                "https://example.test/a.mp4",
                SourceProtocol::Https,
            ),
            (
                "FTP://user:pass@example.test:2121/a.mp4",
                SourceProtocol::Ftp,
                "ftp://user:pass@example.test:2121/a.mp4",
                SourceProtocol::Ftp,
            ),
            (
                "SFTP://example.test/a.mp4",
                SourceProtocol::Sftp,
                "sftp://example.test/a.mp4",
                SourceProtocol::Sftp,
            ),
            (
                "RTSP://example.test/live",
                SourceProtocol::Rtsp,
                "RTSP://example.test/live",
                SourceProtocol::Rtsp,
            ),
            (
                "RTSPS://example.test/live",
                SourceProtocol::Rtsps,
                "RTSPS://example.test/live",
                SourceProtocol::Rtsps,
            ),
            (
                "RTMP://example.test/live",
                SourceProtocol::Rtmp,
                "RTMP://example.test/live",
                SourceProtocol::Rtmp,
            ),
            (
                "RTMPS://example.test/live",
                SourceProtocol::Rtmps,
                "RTMPS://example.test/live",
                SourceProtocol::Rtmps,
            ),
            (
                "RTP://239.0.0.1:5004",
                SourceProtocol::Rtp,
                "RTP://239.0.0.1:5004",
                SourceProtocol::Rtp,
            ),
            (
                "UDP://239.0.0.1:5004",
                SourceProtocol::Udp,
                "UDP://239.0.0.1:5004",
                SourceProtocol::Udp,
            ),
            (
                "SMB://user:secret@Server/Share/My%20Movie.mkv",
                SourceProtocol::Smb,
                r"\\Server\Share\My Movie.mkv",
                SourceProtocol::Unc,
            ),
            (
                "//Server/Share/./Movie.mkv",
                SourceProtocol::Unc,
                r"\\Server\Share\Movie.mkv",
                SourceProtocol::Unc,
            ),
        ];
        for (input, classified, normalized_path, normalized_protocol) in cases {
            let path = Path::new(input);
            assert_eq!(classify_source(path), classified, "{input}");
            let source = normalize_source(path).expect(input);
            assert_eq!(source.path, PathBuf::from(normalized_path), "{input}");
            assert_eq!(source.protocol, normalized_protocol, "{input}");
            assert!(
                super::is_http_url(path)
                    == matches!(classified, SourceProtocol::Http | SourceProtocol::Https),
                "{input}"
            );
        }
    }

    #[test]
    fn network_options_and_timeouts_follow_the_normalized_protocol() {
        let headers = vec![("X-Test".to_owned(), "yes".to_owned())];
        for (input, http_family, live) in [
            ("media.mp4", false, false),
            ("http://example.test/a.mp4", true, false),
            ("https://example.test/a.mp4", true, false),
            ("webdav://example.test/a.mp4", true, false),
            ("webdavs://example.test/a.mp4", true, false),
            ("ftp://example.test/a.mp4", false, false),
            ("sftp://example.test/a.mp4", false, false),
            ("rtsp://example.test/live", false, true),
            ("rtsps://example.test/live", false, true),
            ("rtmp://example.test/live", false, false),
            ("rtmps://example.test/live", false, false),
            ("rtp://239.0.0.1:5004", false, true),
            ("udp://239.0.0.1:5004", false, true),
            ("smb://server/share/a.mp4", false, false),
            (r"\\server\share\a.mp4", false, false),
        ] {
            let source = normalize_source(Path::new(input)).expect(input);
            assert!(source.protocol.is_http_family() == http_family, "{input}");
            assert!(source.protocol.allows_unknown_duration() == live, "{input}");
            assert_eq!(
                source.probe_timeout(),
                if source.protocol.is_remote() {
                    URL_PROBE_TIMEOUT
                } else {
                    PROBE_TIMEOUT
                },
                "{input}"
            );
            assert!(
                source.protocol.http_headers_arg(&headers).is_some() == http_family,
                "{input}"
            );
        }
    }

    #[test]
    fn malformed_sources_are_rejected_without_echoing_secrets() {
        for input in [
            "http://",
            "http://user:password@/media.mp4",
            "http://example.test:bad/media.mp4",
            "http://[::1/media.mp4",
            "http://example.test/%0G",
            "ftp://example.test/%zz",
            "webdav://@example.test/media.mp4",
            "rtsp://example.test",
            "rtp://239.0.0.1:5004/media.mp4",
            "smb://server/share/../secret.mp4",
        ] {
            let error = normalize_source(Path::new(input)).expect_err(input);
            assert_eq!(error.kind, ProbeErrorKind::InvalidMedia, "{input}");
            assert!(!error.message.contains("password"), "{input}");
            assert!(!error.message.contains("secret.mp4"), "{input}");
        }
    }

    #[test]
    fn ftps_is_unsupported_instead_of_downgraded() {
        let error = normalize_source(Path::new(
            "FTPS://user:top-secret@example.test:990/private.mp4",
        ))
        .expect_err("FTPS must be rejected");
        assert_eq!(error.kind, ProbeErrorKind::Unsupported);
        assert!(error.message.contains("no ftps protocol"));
        assert!(error.message.contains("sftp://"));
        assert!(!error.message.contains("top-secret"));
        assert!(!error.message.contains("private.mp4"));
    }

    #[test]
    fn diagnostics_redact_userinfo_and_query_tokens() {
        let redacted = redact_urls_in_text(
            "GET https://user:password@example.test/media.mp4?token=top-secret failed",
        );
        assert!(!redacted.contains("user:password"));
        assert!(!redacted.contains("top-secret"));
        assert!(redacted.contains("https://example.test/…?<redacted>"));

        // Uppercase schemes are redacted too, and ordinary lines allocate nothing.
        assert!(redact_urls_in_text("HTTP://example.test/x").contains("example.test/…"));
        assert!(matches!(
            redact_urls_in_text("plain ffmpeg diagnostic"),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn diagnostics_redact_through_punctuation_inside_urls() {
        for punctuation in [')', ']', '"', '\'', '`', '}'] {
            let input = format!(
                "GET https://alice:{punctuation}password@example.test/media.mp4?token={punctuation}secret failed"
            );
            let redacted = redact_urls_in_text(&input);
            assert!(!redacted.contains("alice"), "{redacted}");
            assert!(!redacted.contains("password"), "{redacted}");
            assert!(!redacted.contains("secret"), "{redacted}");
            assert!(
                redacted.contains("https://example.test/…?<redacted>"),
                "{redacted}"
            );
        }
    }

    #[test]
    fn malformed_authorities_fail_closed_in_direct_and_diagnostic_redaction() {
        for url in [
            "https://alice:pa/ss@example.test/private?token=secret",
            "https://alice:secret@extra@example.test/private?token=secret",
            "https://alice:se%zzcret@example.test/private",
            "https://alice:secret@example.test:bad/private",
            "ftp://alice:se%zzcret@example.test/private",
            "rtsp://alice:secret@extra@example.test/live",
            "smb://alice:se%zzcret@server/share",
        ] {
            assert_eq!(redact_url(url), "<invalid media URL>", "{url}");
            let diagnostic = format!("GET {url} failed");
            assert_eq!(
                redact_urls_in_text(&diagnostic),
                "GET <invalid media URL> failed",
                "{diagnostic}"
            );
            for secret in ["alice", "secret", "private", "token"] {
                assert!(!redact_url(url).contains(secret), "{url}");
            }
        }
    }

    #[test]
    fn signed_urls_and_unc_credentials_are_redacted_in_labels_and_keys() {
        for (url, expected) in [
            (
                "https://alice:secret@example.test/private.mp4?token=secret#part",
                "https://example.test/…?<redacted>",
            ),
            (
                "webdav://alice:secret@example.test/private.mp4?token=secret",
                "webdav://example.test/…?<redacted>",
            ),
            (
                "rtsp://alice:secret@example.test/private?token=secret",
                "rtsp://example.test/…?<redacted>",
            ),
            (
                "smb://alice:secret@server/share/private.mp4?token=secret",
                "smb://server/…?<redacted>",
            ),
        ] {
            assert_eq!(redact_url(url), expected, "{url}");
            assert_eq!(source_display(Path::new(url)), expected, "{url}");
            assert_eq!(source_key(Path::new(url)), expected, "{url}");
            for secret in ["alice", "secret", "private.mp4"] {
                assert!(!source_key(Path::new(url)).contains(secret), "{url}");
            }
        }
        let normalized = normalize_source(Path::new("smb://alice:secret@server/share/private.mp4"))
            .expect("SMB source");
        assert_eq!(source_display(&normalized.path), r"\\server\…");
        let unc = Path::new(r"\\alice:secret@server\share\private.mp4");
        assert_eq!(source_display(unc), r"\\server\…");
        assert!(!source_key(unc).contains("alice"));
        assert!(!source_key(unc).contains("private.mp4"));
        assert_eq!(source_key(Path::new("local.mp4")), "local.mp4");
    }

    #[test]
    fn session_sources_keep_plain_urls_and_omit_credentials_or_tokens() {
        assert_eq!(
            session_source(Path::new("https://example.test/public.mp4")),
            Some("https://example.test/public.mp4".to_owned())
        );
        for source in [
            "https://alice:secret@example.test/private.mp4",
            "https://example.test/private.mp4?token=secret",
            "https://example.test/private.mp4#secret",
            "smb://alice:secret@server/share/private.mp4",
            r"\\alice:secret@server\share\private.mp4",
        ] {
            assert_eq!(session_source(Path::new(source)), None, "{source}");
        }
    }

    #[test]
    fn http_headers_reject_crlf_injection() {
        let valid = vec![("X-Test".to_owned(), "yes".to_owned())];
        assert!(validate_http_headers(&valid).is_ok());
        let invalid = vec![("X-Test".to_owned(), "yes\r\nX-Evil: no".to_owned())];
        assert!(validate_http_headers(&invalid).is_err());
    }

    #[test]
    fn missing_executable_error_explains_the_fix() {
        let error = super::spawn_error(
            "FFmpeg executable 'ffmpeg'",
            std::io::Error::from(std::io::ErrorKind::NotFound),
        );
        assert_eq!(error.kind, ProbeErrorKind::Dependency);
        assert!(error.message.contains("install FFmpeg"));
    }
}

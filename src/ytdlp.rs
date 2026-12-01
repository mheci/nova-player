//! Optional yt-dlp integration. All process work is synchronous and must be run
//! on a worker thread; nothing in this module touches the UI.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use crate::settings::BackendKind;

pub const METADATA_TIMEOUT: Duration = Duration::from_secs(60);
pub const STREAM_TIMEOUT: Duration = Duration::from_secs(30);

const METADATA_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
const STREAM_OUTPUT_LIMIT: usize = 1024 * 1024;
const STDERR_OUTPUT_LIMIT: usize = 64 * 1024;
pub(crate) const MAX_URL_LEN: usize = 16 * 1024;
const MAX_EXTRA_ARGS: usize = 16;
const MAX_EXTRA_ARG_LEN: usize = 512;
const MAX_TITLE_CHARS: usize = 512;
const MAX_FORMAT_HEIGHT: u32 = 16_384;
const MAX_HTTP_HEADERS: usize = 32;
const MAX_HTTP_HEADER_NAME_LEN: usize = 128;
const MAX_HTTP_HEADER_VALUE_LEN: usize = 4096;
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const CANCELLED: &str = "yt-dlp operation cancelled";
const MISSING_YTDLP: &str = "yt-dlp was not found. Install it with `winget install yt-dlp`, set NOVA_YTDLP, or choose yt-dlp.exe in Settings.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    #[default]
    Best,
    AudioOnly,
    P2160,
    P1440,
    P1080,
    P720,
    P480,
    P360,
    P240,
    #[serde(rename = "height")]
    Height(u32),
}

impl Quality {
    pub fn for_height(height: u32) -> Self {
        match height {
            2160 => Self::P2160,
            1440 => Self::P1440,
            1080 => Self::P1080,
            720 => Self::P720,
            480 => Self::P480,
            360 => Self::P360,
            240 => Self::P240,
            height => Self::Height(height),
        }
    }

    pub fn height(self) -> Option<u32> {
        match self {
            Self::P2160 => Some(2160),
            Self::P1440 => Some(1440),
            Self::P1080 => Some(1080),
            Self::P720 => Some(720),
            Self::P480 => Some(480),
            Self::P360 => Some(360),
            Self::P240 => Some(240),
            Self::Height(height) => Some(height),
            Self::Best | Self::AudioOnly => None,
        }
    }

    pub fn is_audio_only(self) -> bool {
        self == Self::AudioOnly
    }

    /// Compatibility selector for callers without metadata. The URL prompt uses
    /// `QualityChoice`'s exact format IDs instead of these aspirational filters.
    pub fn native_selector(self) -> String {
        match self.height() {
            Some(height) => format!("best[height<={height}][acodec!=none][vcodec!=none]"),
            None if self.is_audio_only() => "bestaudio".to_owned(),
            None => "best[acodec!=none][vcodec!=none]/best".to_owned(),
        }
    }

    /// Compatibility selector for callers without metadata. mpv may merge the
    /// separate streams; the URL prompt still supplies exact format IDs.
    pub fn mpv_selector(self) -> String {
        match self.height() {
            Some(height) => format!("bv*[height<={height}]+ba/b[height<={height}]"),
            None if self.is_audio_only() => "ba".to_owned(),
            None => "bv*+ba/b".to_owned(),
        }
    }
}

/// One actual choice exposed by the metadata for one backend.
#[derive(Clone, PartialEq)]
pub struct QualityChoice {
    pub quality: Quality,
    pub label: String,
    pub height: Option<u32>,
    pub title: String,
    pub duration: Option<f64>,
    /// Headers merged from top-level metadata and this exact native format.
    pub http_headers: Option<Vec<(String, String)>>,
    /// Single format ID for native playback (progressive A/V or audio-only).
    pub native_format_id: Option<String>,
    /// Exact mpv video format, when this choice includes video.
    pub mpv_video_format_id: Option<String>,
    /// Exact mpv audio format when it must be merged with the video format.
    pub mpv_audio_format_id: Option<String>,
}

impl QualityChoice {
    pub fn is_audio_only(&self) -> bool {
        self.quality.is_audio_only()
            || (self.mpv_video_format_id.is_none() && self.mpv_audio_format_id.is_some())
    }

    pub fn native_selector(&self) -> Result<String, String> {
        self.native_format_id
            .as_deref()
            .ok_or_else(|| {
                "this quality has no single native/FFmpeg format; choose the mpv backend".to_owned()
            })
            .and_then(|id| {
                valid_format_id(id)
                    .then(|| id.to_owned())
                    .ok_or_else(|| "invalid native yt-dlp format ID".to_owned())
            })
    }

    pub fn mpv_selector(&self) -> Result<String, String> {
        let video = self
            .mpv_video_format_id
            .as_deref()
            .map(|id| {
                valid_format_id(id)
                    .then(|| id.to_owned())
                    .ok_or_else(|| "invalid mpv video format ID".to_owned())
            })
            .transpose()?;
        let audio = self
            .mpv_audio_format_id
            .as_deref()
            .map(|id| {
                valid_format_id(id)
                    .then(|| id.to_owned())
                    .ok_or_else(|| "invalid mpv audio format ID".to_owned())
            })
            .transpose()?;
        match (video, audio) {
            (Some(video), Some(audio)) if video != audio => Ok(format!("{video}+{audio}")),
            (Some(format), _) | (None, Some(format)) => Ok(format),
            (None, None) => Err("this quality has no usable mpv format".to_owned()),
        }
    }
}

impl fmt::Debug for QualityChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QualityChoice")
            .field("quality", &self.quality)
            .field("label", &self.label)
            .field("height", &self.height)
            .field("title", &self.title)
            .field("duration", &self.duration)
            .field("http_headers", &self.http_headers.as_ref().map(Vec::len))
            .field("native_format_id", &self.native_format_id)
            .field("mpv_video_format_id", &self.mpv_video_format_id)
            .field("mpv_audio_format_id", &self.mpv_audio_format_id)
            .finish()
    }
}

/// A usable source format from yt-dlp metadata. DRM, storyboards, unavailable
/// entries, and entries without a direct HTTP(S) URL are omitted.
#[derive(Clone, PartialEq)]
pub struct YtFormat {
    pub format_id: String,
    pub height: Option<u32>,
    pub width: Option<u32>,
    pub vcodec: String,
    pub acodec: String,
    pub ext: String,
    pub protocol: String,
    /// Exact size when supplied, otherwise yt-dlp's approximate size.
    pub filesize: Option<u64>,
    pub filesize_is_estimate: bool,
    pub is_audio_only: bool,
    pub has_video: bool,
    pub has_audio: bool,
    pub url: String,
    pub http_headers: Option<Vec<(String, String)>>,
    pub tbr: Option<f64>,
    pub fps: Option<f64>,
}

impl fmt::Debug for YtFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("YtFormat")
            .field("format_id", &self.format_id)
            .field("height", &self.height)
            .field("width", &self.width)
            .field("vcodec", &self.vcodec)
            .field("acodec", &self.acodec)
            .field("ext", &self.ext)
            .field("protocol", &self.protocol)
            .field("filesize", &self.filesize)
            .field("filesize_is_estimate", &self.filesize_is_estimate)
            .field("is_audio_only", &self.is_audio_only)
            .field("has_video", &self.has_video)
            .field("has_audio", &self.has_audio)
            .field("url", &redacted_url(&self.url))
            .field("http_headers", &self.http_headers.as_ref().map(Vec::len))
            .field("tbr", &self.tbr)
            .field("fps", &self.fps)
            .finish()
    }
}

#[derive(Clone, PartialEq, Default)]
pub struct YtInfo {
    /// Sanitized for display; may be empty when the extractor omits it.
    pub title: String,
    pub duration_secs: Option<f64>,
    pub uploader: Option<String>,
    pub is_live: bool,
    pub webpage_url: Option<String>,
    pub thumbnail: Option<String>,
    /// At least one direct, non-DASH HTTP(S) format containing audio and video.
    pub direct_formats_available: bool,
    /// Sanitized top-level headers inherited by formats without overrides.
    pub http_headers: Option<Vec<(String, String)>>,
    pub formats: Vec<YtFormat>,
}

impl YtInfo {
    pub fn display_title(&self) -> &str {
        if self.title.is_empty() {
            "Untitled video"
        } else {
            &self.title
        }
    }
}

impl fmt::Debug for YtInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("YtInfo")
            .field("title", &self.title)
            .field("duration_secs", &self.duration_secs)
            .field("uploader", &self.uploader)
            .field("is_live", &self.is_live)
            .field(
                "webpage_url",
                &self.webpage_url.as_deref().map(redacted_url),
            )
            .field("thumbnail", &self.thumbnail.as_deref().map(redacted_url))
            .field("direct_formats_available", &self.direct_formats_available)
            .field("http_headers", &self.http_headers.as_ref().map(Vec::len))
            .field("formats", &self.formats)
            .finish()
    }
}

#[derive(Clone, PartialEq)]
pub struct ResolvedStream {
    pub url: String,
    /// Sanitized headers for the exact selected format, when yt-dlp supplied any.
    pub http_headers: Option<Vec<(String, String)>>,
    pub audio_only: bool,
    pub title: String,
    pub duration: Option<f64>,
    pub format_id: String,
    pub height: Option<u32>,
    pub resolution: String,
}

impl fmt::Debug for ResolvedStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedStream")
            .field("url", &redacted_url(&self.url))
            .field("http_headers", &self.http_headers.as_ref().map(Vec::len))
            .field("audio_only", &self.audio_only)
            .field("title", &self.title)
            .field("duration", &self.duration)
            .field("format_id", &self.format_id)
            .field("height", &self.height)
            .field("resolution", &self.resolution)
            .finish()
    }
}

/// Data returned to the UI worker after metadata discovery. A prompt is never
/// constructed with an empty or invented quality list.
#[derive(Clone, PartialEq)]
pub struct QualityPrompt {
    pub url: String,
    pub title: Option<String>,
    pub duration_secs: Option<f64>,
    pub uploader: Option<String>,
    pub is_live: bool,
    pub choices: Vec<QualityChoice>,
}

impl fmt::Debug for QualityPrompt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QualityPrompt")
            .field("url", &redacted_url(&self.url))
            .field("title", &self.title)
            .field("duration_secs", &self.duration_secs)
            .field("uploader", &self.uploader)
            .field("is_live", &self.is_live)
            .field("choices", &self.choices)
            .finish()
    }
}

#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, AtomicOrdering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(AtomicOrdering::SeqCst)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct YtdlpConfig {
    pub enabled: bool,
    /// Empty means auto-discovery. This is a path, never a command line.
    pub path: String,
    /// Preselected default for the next URL prompt; never bypasses the prompt.
    pub quality: Quality,
    /// Browser identifier only, for example `firefox` or `chrome`.
    pub cookies_from_browser: Option<String>,
    /// One long yt-dlp option per item: `--name` or `--name=value`.
    pub extra_args: Vec<String>,
}

impl fmt::Debug for YtdlpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("YtdlpConfig")
            .field("enabled", &self.enabled)
            .field("path", &self.path)
            .field("quality", &self.quality)
            .field("cookies_from_browser", &self.cookies_from_browser)
            .field("extra_args", &self.extra_args.len())
            .finish()
    }
}

impl Default for YtdlpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            path: String::new(),
            quality: Quality::Best,
            cookies_from_browser: None,
            extra_args: Vec::new(),
        }
    }
}

impl YtdlpConfig {
    /// Validate persisted settings without launching a process.
    pub fn validate(&self) -> Result<(), String> {
        validate_path_text(&self.path)?;
        if let Some(browser) = &self.cookies_from_browser {
            let browser = browser.trim();
            if browser.is_empty()
                || browser.len() > 64
                || self
                    .cookies_from_browser
                    .as_deref()
                    .is_some_and(|browser| browser.chars().any(char::is_control))
                || !browser
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-'))
            {
                return Err(
                    "invalid yt-dlp cookies_from_browser: use a browser identifier such as chrome or firefox (no paths or spaces)"
                        .into(),
                );
            }
        }
        if self.extra_args.len() > MAX_EXTRA_ARGS {
            return Err(format!(
                "invalid yt-dlp extra_args: at most {MAX_EXTRA_ARGS} arguments are allowed"
            ));
        }
        for (index, arg) in self.extra_args.iter().enumerate() {
            if arg.is_empty()
                || arg.len() > MAX_EXTRA_ARG_LEN
                || arg.chars().any(char::is_control)
                || arg != arg.trim()
                || !arg.starts_with("--")
                || arg.starts_with("---")
            {
                return Err(format!(
                    "invalid yt-dlp extra_args[{index}]: use one --option or --option=value per item, at most {MAX_EXTRA_ARG_LEN} bytes, with no control characters or positional arguments"
                ));
            }
            let option = arg.trim_start_matches('-');
            let name = option.split_once('=').map_or(option, |(name, _)| name);
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            {
                return Err(format!(
                    "invalid yt-dlp extra_args[{index}]: use a long option name containing only ASCII letters, digits, and hyphens"
                ));
            }
            if name.eq_ignore_ascii_case("format") {
                return Err(
                    "yt-dlp extra_args cannot override the exact format selected in the quality prompt"
                        .into(),
                );
            }
        }
        Ok(())
    }

    /// Resolve the configured executable, returning an actionable dependency error.
    pub fn resolve_executable(&self) -> Result<PathBuf, String> {
        self.validate()?;
        if !self.enabled {
            return Err("YouTube support is disabled in Settings.".into());
        }
        let configured = self.path.trim();
        if configured.is_empty() {
            return find_ytdlp().ok_or_else(|| MISSING_YTDLP.to_owned());
        }
        let path = PathBuf::from(configured);
        if !path.is_file() {
            return Err(format!(
                "yt-dlp was not found at {}. {MISSING_YTDLP}",
                path.display()
            ));
        }
        if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
        {
            return Err(
                "invalid yt-dlp path: choose yt-dlp.exe, not a .bat/.cmd shell script".into(),
            );
        }
        Ok(path)
    }
}

/// Accept only a single HTTP(S) URL, ignoring surrounding whitespace.
pub fn is_supported_url(input: &str) -> bool {
    normalize_url(input).is_ok()
}

/// Trim and validate a URL. Metadata is never used as a filesystem path.
pub fn normalize_url(input: &str) -> Result<String, String> {
    let url = input.trim();
    let invalid = || {
        "unsupported URL: enter a single http:// or https:// media URL, not a local path or shell command"
            .to_owned()
    };
    if url.is_empty() || url.len() > MAX_URL_LEN || url.chars().any(char::is_control) {
        return Err(invalid());
    }
    if url.chars().any(char::is_whitespace)
        || url.contains(['\\', '\'', '"', '`', '<', '>', '|', '{', '}', '^', ';', '$'])
        || url.contains("&&")
    {
        return Err(invalid());
    }
    let (scheme, rest) = url.split_once("://").ok_or_else(invalid)?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(invalid());
    }
    let authority = rest.split(['/', '?', '#']).next().ok_or_else(invalid)?;
    if authority.is_empty() || authority.contains('@') || !valid_authority(authority) {
        return Err(invalid());
    }
    let before_query = rest.split(['?', '#']).next().unwrap_or(rest);
    if before_query.contains('&') {
        return Err(invalid());
    }
    Ok(url.to_owned())
}

pub(crate) fn redacted_url(url: &str) -> String {
    if url
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("magnet:?"))
    {
        return "magnet:?xt=urn:btih:<redacted>".to_owned();
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return "<invalid URL>".to_owned();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let suffix = &rest[authority_end..];
    let mut redacted = format!("{scheme}://{host}/…");
    if suffix.contains(['?', '#']) {
        redacted.push_str("?<redacted>");
    }
    redacted
}

fn valid_authority(authority: &str) -> bool {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return false;
        };
        if rest[..end].parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        let suffix = &rest[end + 1..];
        return suffix.is_empty() || valid_port(suffix.strip_prefix(':').unwrap_or_default());
    }
    if authority.matches(':').count() > 1 {
        return false;
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if port.is_some_and(|port| !valid_port(port)) {
        return false;
    }
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.chars().count() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_alphanumeric() || c == '-')
    })
}

fn valid_port(port: &str) -> bool {
    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok()
}

fn validate_path_text(path: &str) -> Result<(), String> {
    if path.len() > 4096
        || path.chars().any(char::is_control)
        || path.contains('|')
        || (!path.trim().is_empty() && path != path.trim())
    {
        return Err(
            "invalid yt-dlp path: use a plain executable path without control characters, pipes, or surrounding whitespace"
                .into(),
        );
    }
    Ok(())
}

/// Discover yt-dlp in the documented order.
pub fn find_ytdlp() -> Option<PathBuf> {
    #[cfg(windows)]
    const NAME: &str = "yt-dlp.exe";
    #[cfg(not(windows))]
    const NAME: &str = "yt-dlp";
    if let Some(path) = std::env::var_os("NOVA_YTDLP") {
        let path = PathBuf::from(path);
        if is_ytdlp_executable(&path) {
            return Some(path);
        }
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(NAME));
            if let Some(path) = crate::runtime::bundled_tool(&exe, NAME) {
                candidates.push(path);
            }
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            candidates.push(dir.join(NAME));
        }
    }
    #[cfg(windows)]
    if let Some(base) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(
            PathBuf::from(base)
                .join("Programs")
                .join("yt-dlp")
                .join(NAME),
        );
    }
    #[cfg(windows)]
    if let Some(base) = std::env::var_os("APPDATA") {
        candidates.push(PathBuf::from(base).join("yt-dlp").join(NAME));
    }
    #[cfg(windows)]
    for key in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
        if let Some(base) = std::env::var_os(key) {
            candidates.push(PathBuf::from(base).join("yt-dlp").join(NAME));
        }
    }
    candidates
        .into_iter()
        .find(|path| is_ytdlp_executable(path))
}

fn is_ytdlp_executable(path: &Path) -> bool {
    path.is_file()
        && !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
}

/// Build the modal choices from actual usable formats. `Auto` must be resolved
/// to Native or Mpv by the caller first.
pub fn available_qualities(
    info: &YtInfo,
    backend: BackendKind,
) -> Result<Vec<QualityChoice>, String> {
    let backend = match backend {
        BackendKind::Native => BackendKind::Native,
        BackendKind::Mpv => BackendKind::Mpv,
        BackendKind::Auto => {
            return Err("resolve the Auto backend before listing YouTube qualities".into())
        }
    };
    let usable: Vec<&YtFormat> = info
        .formats
        .iter()
        .filter(|format| match backend {
            BackendKind::Native => native_single_usable(format),
            BackendKind::Mpv => format.has_video || format.has_audio,
            BackendKind::Auto => false,
        })
        .collect();
    if usable.is_empty() {
        return Err(match backend {
            BackendKind::Native => {
                "yt-dlp metadata exposed no usable single-URL audio/video formats for native playback; refresh/retry or use mpv"
                    .to_owned()
            }
            _ => "yt-dlp metadata exposed no usable formats for mpv; refresh/retry".to_owned(),
        });
    }

    let mut choices = Vec::new();
    if backend == BackendKind::Mpv {
        if let Some(video) = best_video(usable.iter().copied()) {
            let audio = if video.has_audio {
                None
            } else {
                best_audio(usable.iter().copied()).map(|format| format.format_id.clone())
            };
            choices.push(QualityChoice {
                quality: Quality::Best,
                label: "Best available".to_owned(),
                height: video.height,
                title: info.title.clone(),
                duration: info.duration_secs,
                http_headers: video
                    .has_audio
                    .then(|| video.http_headers.clone())
                    .flatten(),
                native_format_id: native_single_usable(video).then(|| video.format_id.clone()),
                mpv_video_format_id: Some(video.format_id.clone()),
                mpv_audio_format_id: audio,
            });
        } else if let Some(audio) = best_audio(usable.iter().copied()) {
            choices.push(audio_choice(audio, info, Quality::Best, "Best available"));
        }
    } else if let Some(format) = best_video(usable.iter().copied()) {
        choices.push(QualityChoice {
            quality: Quality::Best,
            label: "Best available".to_owned(),
            height: format.height,
            title: info.title.clone(),
            duration: info.duration_secs,
            http_headers: format.http_headers.clone(),
            native_format_id: Some(format.format_id.clone()),
            mpv_video_format_id: Some(format.format_id.clone()),
            mpv_audio_format_id: None,
        });
    } else if let Some(audio) = best_audio(usable.iter().copied()) {
        choices.push(audio_choice(audio, info, Quality::Best, "Best available"));
    }

    let mut heights: Vec<u32> = usable
        .iter()
        .filter(|format| format.has_video)
        .filter_map(|format| format.height)
        .collect();
    heights.sort_unstable_by(|a, b| b.cmp(a));
    heights.dedup();
    for height in heights {
        let selected = best_video(
            usable
                .iter()
                .copied()
                .filter(|format| format.has_video && format.height == Some(height)),
        );
        let Some(format) = selected else { continue };
        let quality = Quality::for_height(height);
        let label = resolution_label(format, height);
        if backend == BackendKind::Mpv {
            let audio = if format.has_audio {
                None
            } else {
                best_audio(usable.iter().copied()).map(|audio| audio.format_id.clone())
            };
            choices.push(QualityChoice {
                quality,
                label,
                height: Some(height),
                title: info.title.clone(),
                duration: info.duration_secs,
                http_headers: format
                    .has_audio
                    .then(|| format.http_headers.clone())
                    .flatten(),
                native_format_id: native_single_usable(format).then(|| format.format_id.clone()),
                mpv_video_format_id: Some(format.format_id.clone()),
                mpv_audio_format_id: audio,
            });
        } else {
            choices.push(QualityChoice {
                quality,
                label,
                height: Some(height),
                title: info.title.clone(),
                duration: info.duration_secs,
                http_headers: format.http_headers.clone(),
                native_format_id: Some(format.format_id.clone()),
                mpv_video_format_id: Some(format.format_id.clone()),
                mpv_audio_format_id: None,
            });
        }
    }
    if let Some(audio) = best_audio(usable.iter().copied()) {
        choices.push(audio_choice(audio, info, Quality::AudioOnly, "Audio only"));
    }
    Ok(choices)
}

fn audio_choice(format: &YtFormat, info: &YtInfo, quality: Quality, label: &str) -> QualityChoice {
    QualityChoice {
        quality,
        label: label.to_owned(),
        height: None,
        title: info.title.clone(),
        duration: info.duration_secs,
        http_headers: format.http_headers.clone(),
        native_format_id: native_single_usable(format).then(|| format.format_id.clone()),
        mpv_video_format_id: None,
        mpv_audio_format_id: Some(format.format_id.clone()),
    }
}

fn resolution_label(format: &YtFormat, height: u32) -> String {
    let mut label = format!("{height}p");
    let mut details = Vec::new();
    if let Some(width) = format.width {
        details.push(format!("{width}x{height}"));
    }
    if !format.ext.is_empty() {
        details.push(format.ext.clone());
    }
    if !details.is_empty() {
        label.push_str(&format!(" ({})", details.join(", ")));
    }
    label
}

fn best_video<'a>(formats: impl Iterator<Item = &'a YtFormat>) -> Option<&'a YtFormat> {
    formats
        .filter(|format| format.has_video)
        .reduce(|best, candidate| {
            if compare_video(candidate, best) == Ordering::Greater {
                candidate
            } else {
                best
            }
        })
}

fn best_audio<'a>(formats: impl Iterator<Item = &'a YtFormat>) -> Option<&'a YtFormat> {
    formats
        .filter(|format| format.has_audio)
        .reduce(|best, candidate| {
            if compare_audio(candidate, best) == Ordering::Greater {
                candidate
            } else {
                best
            }
        })
}

fn compare_video(a: &YtFormat, b: &YtFormat) -> Ordering {
    a.height
        .unwrap_or(0)
        .cmp(&b.height.unwrap_or(0))
        .then_with(|| number_cmp(a.tbr, b.tbr))
        .then_with(|| number_cmp(a.fps, b.fps))
        .then_with(|| a.filesize.cmp(&b.filesize))
        .then_with(|| a.format_id.cmp(&b.format_id))
}

fn compare_audio(a: &YtFormat, b: &YtFormat) -> Ordering {
    a.is_audio_only
        .cmp(&b.is_audio_only)
        .then_with(|| number_cmp(a.tbr, b.tbr))
        .then_with(|| a.filesize.cmp(&b.filesize))
        .then_with(|| a.format_id.cmp(&b.format_id))
}

fn number_cmp(a: Option<f64>, b: Option<f64>) -> Ordering {
    a.unwrap_or(0.0).total_cmp(&b.unwrap_or(0.0))
}

/// Run metadata discovery, then build a non-empty prompt. Any metadata or
/// backend-format error is returned so the UI can offer Retry instead of an
/// empty or invented quality list. Blocking: call from a worker thread.
pub fn prepare_url_prompt(
    url: &str,
    config: &YtdlpConfig,
    backend: BackendKind,
    cancel: &CancelToken,
) -> Result<QualityPrompt, String> {
    if cancel.is_cancelled() {
        return Err(CANCELLED.into());
    }
    if backend == BackendKind::Auto {
        return Err("resolve the Auto backend before preparing a YouTube quality prompt".into());
    }
    let url = normalize_url(url)?;
    let info = fetch_metadata_cancellable(&url, config, cancel)?;
    if cancel.is_cancelled() {
        return Err(CANCELLED.into());
    }
    let choices = available_qualities(&info, backend)?;
    Ok(QualityPrompt {
        url,
        title: (!info.title.is_empty()).then_some(info.title),
        duration_secs: info.duration_secs,
        uploader: info.uploader,
        is_live: info.is_live,
        choices,
    })
}

/// Run metadata discovery. Blocking: call from a worker thread.
pub fn fetch_metadata(url: &str, config: &YtdlpConfig) -> Result<YtInfo, String> {
    fetch_metadata_cancellable(url, config, &CancelToken::new())
}

pub fn fetch_metadata_cancellable(
    url: &str,
    config: &YtdlpConfig,
    cancel: &CancelToken,
) -> Result<YtInfo, String> {
    let url = normalize_url(url)?;
    let executable = config.resolve_executable()?;
    let output = run_ytdlp(
        &executable,
        config,
        &["-J"],
        &url,
        RunKind::Metadata,
        cancel,
    )?;
    if output.stdout.truncated {
        return Err("yt-dlp metadata exceeded the 8 MiB output limit".into());
    }
    parse_metadata(&String::from_utf8_lossy(&output.stdout.data))
}

/// Resolve the exact single native format selected in the prompt.
/// Blocking: call from a worker thread.
pub fn resolve_stream(
    url: &str,
    choice: &QualityChoice,
    config: &YtdlpConfig,
) -> Result<ResolvedStream, String> {
    resolve_stream_cancellable(url, choice, config, &CancelToken::new())
}

pub fn resolve_stream_cancellable(
    url: &str,
    choice: &QualityChoice,
    config: &YtdlpConfig,
    cancel: &CancelToken,
) -> Result<ResolvedStream, String> {
    let url = normalize_url(url)?;
    let executable = config.resolve_executable()?;
    let selector = choice.native_selector()?;
    let output = run_ytdlp(
        &executable,
        config,
        &["-g", "-f", &selector],
        &url,
        RunKind::Stream,
        cancel,
    )?;
    if output.stdout.truncated {
        return Err("yt-dlp stream resolution exceeded the 1 MiB output limit".into());
    }
    parse_resolved_stream(&String::from_utf8_lossy(&output.stdout.data), choice)
}

/// Path-free mpv playback arguments for a validated prompt choice. Append these
/// after user mpv options and before the `--` URL separator; the caller adds
/// `--ytdl=yes`, executable/script options, and the URL separately.
pub fn mpv_playback_args(choice: &QualityChoice) -> Vec<String> {
    let mut args = Vec::new();
    if let Ok(selector) = choice.mpv_selector() {
        args.push(format!("--ytdl-format={selector}"));
    }
    if choice.is_audio_only() {
        args.push("--vid=no".to_owned());
    }
    args
}

/// Exact mpv arguments for the selected prompt choice. Append these after user
/// mpv options and before the `--` URL separator.
pub fn mpv_args(config: &YtdlpConfig, choice: &QualityChoice) -> Result<Vec<String>, String> {
    choice.mpv_selector()?;
    let executable = config.resolve_executable()?;
    let path = executable.to_string_lossy();
    // shortcut: mpv list options cannot safely quote every delimiter here; reject instead of guessing.
    if path.contains([',', ';', '[', ']', '|']) {
        return Err(
            "yt-dlp path contains mpv list delimiters; move it to a folder without commas, semicolons, brackets, or pipes"
                .into(),
        );
    }
    let mut args = vec!["--ytdl=yes".to_owned()];
    args.extend(mpv_playback_args(choice));
    args.push(format!("--script-opts=ytdl_hook-ytdl_path={path}"));
    if let Some(browser) = config
        .cookies_from_browser
        .as_deref()
        .map(str::trim)
        .filter(|browser| !browser.is_empty())
    {
        args.push(format!(
            "--ytdl-raw-options-append=cookies-from-browser={browser}"
        ));
    }
    for arg in &config.extra_args {
        if arg.contains([',', ';', '[', ']', '|']) {
            return Err(
                "yt-dlp extra argument contains mpv list delimiters; remove commas, semicolons, brackets, or pipes, or use the native backend"
                    .into(),
            );
        }
        let option = arg.trim_start_matches('-');
        let option = match option.split_once('=') {
            Some((name, value)) => format!("{name}={value}"),
            None => format!("{option}="),
        };
        args.push(format!("--ytdl-raw-options-append={option}"));
    }
    args.push("--ytdl-raw-options-append=no-playlist=".to_owned());
    Ok(args)
}

/// Parse single-video `yt-dlp -J` output without trusting extractor fields as
/// local paths. Playlist-shaped results and scheduled streams are rejected.
pub fn parse_metadata(json: &str) -> Result<YtInfo, String> {
    let value: Value = serde_json::from_str(json)
        .map_err(|e| format!("yt-dlp returned invalid metadata JSON: {e}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "yt-dlp metadata must be a JSON object".to_owned())?;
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
        return Err(
            "yt-dlp returned a playlist or entries for a single-video URL; open one video URL instead"
                .into(),
        );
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
        return Err(
            "yt-dlp reports a scheduled premiere/upcoming live stream; wait until it starts".into(),
        );
    }
    let title = match object.get("title") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(title)) => sanitize_title(title),
        Some(_) => return Err("yt-dlp metadata title must be a string".into()),
    };
    let uploader = optional_text(object.get("uploader"), "uploader")?;
    let webpage_url = optional_url(object.get("webpage_url"), "webpage_url")?;
    let thumbnail = optional_url(object.get("thumbnail"), "thumbnail")?;
    let duration_secs = object
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|duration| duration.is_finite() && *duration >= 0.0);
    let http_headers = parse_http_headers(object.get("http_headers"), "top-level")?;
    let formats = parse_formats(object, http_headers.as_deref())?;
    let direct_formats_available = formats.iter().any(native_usable);
    Ok(YtInfo {
        title,
        duration_secs,
        uploader,
        is_live: match live_status.as_deref() {
            Some("is_live") => true,
            Some("post_live" | "was_live" | "not_live") => false,
            _ => object
                .get("is_live")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        webpage_url,
        thumbnail,
        direct_formats_available,
        http_headers,
        formats,
    })
}

fn parse_formats(
    object: &Map<String, Value>,
    inherited_headers: Option<&[(String, String)]>,
) -> Result<Vec<YtFormat>, String> {
    let mut formats = Vec::new();
    let mut seen = HashSet::new();
    for key in ["formats", "requested_formats", "required_formats"] {
        if let Some(entries) = object.get(key).and_then(Value::as_array) {
            for entry in entries {
                if let Some(format) = parse_format(entry, inherited_headers)? {
                    if seen.insert(format.format_id.clone()) {
                        formats.push(format);
                    }
                }
            }
        }
    }
    if let Some(format) = parse_format(&Value::Object(object.clone()), inherited_headers)? {
        if seen.insert(format.format_id.clone()) {
            formats.push(format);
        }
    }
    Ok(formats)
}

fn parse_format(
    value: &Value,
    inherited_headers: Option<&[(String, String)]>,
) -> Result<Option<YtFormat>, String> {
    let Some(object) = value.as_object() else {
        return Ok(None);
    };
    if [
        "is_storyboard",
        "has_drm",
        "is_drm",
        "broken",
        "fragmented_broken",
        "unavailable",
    ]
    .iter()
    .any(|key| object.get(*key).and_then(Value::as_bool).unwrap_or(false))
    {
        return Ok(None);
    }
    if let Some(availability) = object.get("availability").and_then(Value::as_str) {
        if !availability.eq_ignore_ascii_case("available") {
            return Ok(None);
        }
    }
    let Some(format_id) = object.get("format_id").and_then(Value::as_str) else {
        return Ok(None);
    };
    let format_id = format_id.trim();
    if !valid_format_id(format_id) {
        return Ok(None);
    }
    let Some(url) = object
        .get("url")
        .and_then(Value::as_str)
        .and_then(|url| normalize_url(url).ok())
    else {
        return Ok(None);
    };
    let Some(protocol) = clean_format_field(object.get("protocol")) else {
        return Ok(None);
    };
    if protocol.is_empty() || protocol.eq_ignore_ascii_case("unknown") {
        return Ok(None);
    }
    let Some(vcodec) = clean_format_field(object.get("vcodec")) else {
        return Ok(None);
    };
    let Some(acodec) = clean_format_field(object.get("acodec")) else {
        return Ok(None);
    };
    let has_video = !vcodec.is_empty() && !vcodec.eq_ignore_ascii_case("none");
    let has_audio = !acodec.is_empty() && !acodec.eq_ignore_ascii_case("none");
    if !has_video && !has_audio {
        return Ok(None);
    }
    let Some(ext) = clean_format_field(object.get("ext")) else {
        return Ok(None);
    };
    let own_headers = parse_http_headers(object.get("http_headers"), "format")?;
    let http_headers = merge_http_headers(inherited_headers, own_headers)?;
    let filesize = object.get("filesize").and_then(Value::as_u64);
    let filesize_approx = object.get("filesize_approx").and_then(Value::as_u64);
    Ok(Some(YtFormat {
        format_id: format_id.to_owned(),
        height: valid_dimension(object.get("height"), MAX_FORMAT_HEIGHT),
        width: valid_dimension(object.get("width"), 65_535),
        vcodec,
        acodec,
        ext,
        protocol,
        filesize: filesize.or(filesize_approx),
        filesize_is_estimate: filesize.is_none() && filesize_approx.is_some(),
        is_audio_only: has_audio && !has_video,
        has_video,
        has_audio,
        url,
        http_headers,
        tbr: finite_number(object.get("tbr")),
        fps: finite_number(object.get("fps")),
    }))
}

fn clean_format_field(value: Option<&Value>) -> Option<String> {
    match value {
        None | Some(Value::Null) => Some(String::new()),
        Some(Value::String(text))
            if !text.is_empty() && text.len() <= 128 && !text.chars().any(char::is_control) =>
        {
            Some(text.trim().to_owned())
        }
        Some(_) => None,
    }
}

fn parse_http_headers(
    value: Option<&Value>,
    field: &str,
) -> Result<Option<Vec<(String, String)>>, String> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let Some(object) = value.as_object() else {
        return Err(invalid_http_headers(field));
    };
    let mut headers: Vec<(String, String)> = Vec::new();
    for (name, value) in object {
        let Some(value) = value.as_str() else {
            return Err(invalid_http_headers(field));
        };
        if value.chars().any(char::is_control) {
            return Err(invalid_http_headers(field));
        }
        let value = value.trim();
        if !valid_http_header_name(name) || value.len() > MAX_HTTP_HEADER_VALUE_LEN {
            return Err(invalid_http_headers(field));
        }
        if let Some(index) = headers
            .iter()
            .position(|(existing, _)| existing.eq_ignore_ascii_case(name))
        {
            headers[index] = (name.clone(), value.to_owned());
        } else {
            headers.push((name.clone(), value.to_owned()));
        }
    }
    validate_http_headers(&headers, field)?;
    Ok((!headers.is_empty()).then_some(headers))
}

fn merge_http_headers(
    inherited: Option<&[(String, String)]>,
    overrides: Option<Vec<(String, String)>>,
) -> Result<Option<Vec<(String, String)>>, String> {
    let mut headers = inherited
        .map(|headers| headers.to_vec())
        .unwrap_or_default();
    for (name, value) in overrides.unwrap_or_default() {
        if let Some(index) = headers
            .iter()
            .position(|(existing, _)| existing.eq_ignore_ascii_case(&name))
        {
            headers[index] = (name, value);
        } else {
            headers.push((name, value));
        }
    }
    validate_http_headers(&headers, "merged")?;
    Ok((!headers.is_empty()).then_some(headers))
}

fn validate_http_headers(headers: &[(String, String)], field: &str) -> Result<(), String> {
    if headers.len() > MAX_HTTP_HEADERS {
        return Err(invalid_http_headers(field));
    }
    let mut total = 0usize;
    for (name, value) in headers {
        if !valid_http_header_name(name)
            || name.len() > MAX_HTTP_HEADER_NAME_LEN
            || value.len() > MAX_HTTP_HEADER_VALUE_LEN
            || value.chars().any(char::is_control)
        {
            return Err(invalid_http_headers(field));
        }
        total = total
            .saturating_add(name.len())
            .saturating_add(value.len())
            .saturating_add(4);
        if total > MAX_HTTP_HEADER_BYTES {
            return Err(invalid_http_headers(field));
        }
    }
    Ok(())
}

fn valid_http_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_HTTP_HEADER_NAME_LEN
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn invalid_http_headers(field: &str) -> String {
    format!("yt-dlp metadata {field} contains invalid HTTP headers")
}

fn valid_dimension(value: Option<&Value>, max: u32) -> Option<u32> {
    value
        .and_then(Value::as_u64)
        .and_then(|height| u32::try_from(height).ok())
        .filter(|height| *height > 0 && *height <= max)
}

fn finite_number(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite() && *number >= 0.0)
}

fn valid_format_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn native_usable(format: &YtFormat) -> bool {
    format.has_video && format.has_audio && !is_dash(format)
}

fn native_single_usable(format: &YtFormat) -> bool {
    format.has_audio && !is_dash(format)
}

fn is_dash(format: &YtFormat) -> bool {
    format.protocol.to_ascii_lowercase().contains("dash")
}

fn optional_text(value: Option<&Value>, field: &str) -> Result<Option<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let text = sanitize_title(text);
            Ok((!text.is_empty()).then_some(text))
        }
        Some(_) => Err(format!("yt-dlp metadata {field} must be a string")),
    }
}

fn optional_url(value: Option<&Value>, field: &str) -> Result<Option<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(url)) if url.trim().is_empty() => Ok(None),
        Some(Value::String(url)) => normalize_url(url)
            .map(Some)
            .map_err(|_| format!("yt-dlp metadata {field} must be an http(s) URL")),
        Some(_) => Err(format!("yt-dlp metadata {field} must be a string")),
    }
}

/// Parse `yt-dlp -g` output for the exact selected format. Separate DASH URLs
/// are rejected, never concatenated. UI/display fields and headers come from
/// the validated `QualityChoice`, not from the resolved URL.
pub fn parse_resolved_stream(
    output: &str,
    choice: &QualityChoice,
) -> Result<ResolvedStream, String> {
    let mut urls = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let Some(first) = urls.next() else {
        return Err("yt-dlp returned no stream URL; refresh the quality choices or use mpv".into());
    };
    if urls.next().is_some() {
        return Err(
            "yt-dlp returned multiple URLs: single-format unavailable for native playback; refresh the quality choices or use mpv (URLs are never concatenated)"
                .into(),
        );
    }
    let format_id = choice.native_selector()?;
    let resolution = if choice.is_audio_only() {
        "Audio only".to_owned()
    } else {
        choice
            .height
            .map_or_else(|| "Video".to_owned(), |height| format!("{height}p"))
    };
    Ok(ResolvedStream {
        url: normalize_url(first)?,
        http_headers: choice.http_headers.clone(),
        audio_only: choice.is_audio_only(),
        title: if choice.title.is_empty() {
            "Untitled video".to_owned()
        } else {
            choice.title.clone()
        },
        duration: choice.duration,
        format_id,
        height: choice.height,
        resolution,
    })
}

/// Remove controls, bidi overrides, and excessive whitespace from UI titles.
pub fn sanitize_title(title: &str) -> String {
    let mut result = String::new();
    let mut chars = 0usize;
    let mut pending_space = false;
    for ch in title.chars() {
        if ch.is_control() || matches!(ch as u32, 0x202A..=0x202E | 0x2066..=0x2069) {
            pending_space = !result.is_empty();
            continue;
        }
        if ch.is_whitespace() {
            pending_space = !result.is_empty();
            continue;
        }
        if chars == MAX_TITLE_CHARS {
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

#[derive(Clone, Copy)]
enum RunKind {
    Metadata,
    Stream,
}

impl RunKind {
    fn timeout(self) -> Duration {
        match self {
            Self::Metadata => METADATA_TIMEOUT,
            Self::Stream => STREAM_TIMEOUT,
        }
    }

    fn stdout_limit(self) -> usize {
        match self {
            Self::Metadata => METADATA_OUTPUT_LIMIT,
            Self::Stream => STREAM_OUTPUT_LIMIT,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Metadata => "metadata discovery",
            Self::Stream => "stream resolution",
        }
    }
}

struct ProcessOutput {
    stdout: Capture,
}

#[derive(Default)]
struct Capture {
    data: Vec<u8>,
    truncated: bool,
    read_error: Option<String>,
}

impl Capture {
    fn append(&mut self, chunk: &[u8], limit: usize, keep_tail: bool) {
        if !keep_tail {
            let take = chunk.len().min(limit.saturating_sub(self.data.len()));
            self.data.extend_from_slice(&chunk[..take]);
            self.truncated |= take < chunk.len();
            return;
        }
        if chunk.len() >= limit {
            self.data.clear();
            self.data.extend_from_slice(&chunk[chunk.len() - limit..]);
            self.truncated = true;
            return;
        }
        let excess = self
            .data
            .len()
            .saturating_add(chunk.len())
            .saturating_sub(limit);
        if excess > 0 {
            self.data.drain(..excess);
            self.truncated = true;
        }
        self.data.extend_from_slice(chunk);
    }
}

fn run_ytdlp(
    executable: &Path,
    config: &YtdlpConfig,
    mode_args: &[&str],
    url: &str,
    kind: RunKind,
    cancel: &CancelToken,
) -> Result<ProcessOutput, String> {
    if cancel.is_cancelled() {
        return Err(CANCELLED.into());
    }
    let mut command = Command::new(executable);
    command.args(&config.extra_args);
    command.args(mode_args);
    command.args(["--no-warnings", "--no-playlist"]);
    if let Some(browser) = config
        .cookies_from_browser
        .as_deref()
        .map(str::trim)
        .filter(|browser| !browser.is_empty())
    {
        command.arg(format!("--cookies-from-browser={browser}"));
    }
    command.arg("--").arg(url);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().map_err(|e| {
        format!(
            "could not start yt-dlp at {}: {e}. {MISSING_YTDLP}",
            executable.display()
        )
    })?;
    if cancel.is_cancelled() {
        terminate(&mut child);
        return Err(CANCELLED.into());
    }
    let Some(stdout) = child.stdout.take() else {
        terminate(&mut child);
        return Err("could not capture yt-dlp stdout".into());
    };
    let Some(stderr) = child.stderr.take() else {
        terminate(&mut child);
        return Err("could not capture yt-dlp stderr".into());
    };

    let stdout_limit = kind.stdout_limit();
    let (stdout_tx, stdout_rx) = mpsc::channel();
    let stdout_worker = thread::Builder::new()
        .name("nova-ytdlp-stdout".into())
        .spawn(move || {
            let capture = read_capture(stdout, stdout_limit, false);
            let _ = stdout_tx.send(capture);
        });
    if let Err(e) = stdout_worker {
        terminate(&mut child);
        return Err(format!("could not monitor yt-dlp stdout: {e}"));
    }
    let (stderr_tx, stderr_rx) = mpsc::channel();
    let stderr_worker = thread::Builder::new()
        .name("nova-ytdlp-stderr".into())
        .spawn(move || {
            let capture = read_capture(stderr, STDERR_OUTPUT_LIMIT, true);
            let _ = stderr_tx.send(capture);
        });
    if let Err(e) = stderr_worker {
        terminate(&mut child);
        let _ = stdout_rx.recv_timeout(Duration::from_secs(1));
        return Err(format!("could not monitor yt-dlp stderr: {e}"));
    }

    let deadline = Instant::now() + kind.timeout();
    let status = loop {
        if cancel.is_cancelled() {
            terminate(&mut child);
            let _ = stdout_rx.recv_timeout(Duration::from_secs(1));
            let _ = stderr_rx.recv_timeout(Duration::from_secs(1));
            return Err(CANCELLED.into());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    terminate(&mut child);
                    let _ = stdout_rx.recv_timeout(Duration::from_secs(1));
                    let _ = stderr_rx.recv_timeout(Duration::from_secs(1));
                    return Err(format!(
                        "yt-dlp {} timed out after {}s; check the network/site or try again",
                        kind.label(),
                        kind.timeout().as_secs()
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                terminate(&mut child);
                let _ = stdout_rx.recv_timeout(Duration::from_secs(1));
                let _ = stderr_rx.recv_timeout(Duration::from_secs(1));
                return Err(format!("could not wait for yt-dlp: {e}"));
            }
        }
    };
    if cancel.is_cancelled() {
        let _ = stdout_rx.recv_timeout(Duration::from_secs(1));
        let _ = stderr_rx.recv_timeout(Duration::from_secs(1));
        return Err(CANCELLED.into());
    }
    let stdout = stdout_rx
        .recv_timeout(Duration::from_secs(1))
        .map_err(|_| "yt-dlp stdout did not close after the process exited".to_owned())?;
    let stderr = stderr_rx
        .recv_timeout(Duration::from_secs(1))
        .map_err(|_| "yt-dlp stderr did not close after the process exited".to_owned())?;
    for (name, capture) in [("stdout", &stdout), ("stderr", &stderr)] {
        if let Some(error) = &capture.read_error {
            return Err(format!("could not read yt-dlp {name}: {error}"));
        }
    }
    if !status.success() {
        let detail = failure_detail(&stderr, &stdout);
        return Err(format!(
            "yt-dlp {} failed ({}): {detail}",
            kind.label(),
            status
        ));
    }
    Ok(ProcessOutput { stdout })
}

fn read_capture(mut reader: impl Read + Send, limit: usize, keep_tail: bool) -> Capture {
    let mut capture = Capture::default();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => capture.append(&chunk[..count], limit, keep_tail),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                capture.read_error = Some(error.to_string());
                break;
            }
        }
    }
    capture
}

fn failure_detail(stderr: &Capture, stdout: &Capture) -> String {
    let source = if stderr.data.is_empty() {
        stdout
    } else {
        stderr
    };
    let text = String::from_utf8_lossy(&source.data);
    let mut lines: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let clean: String = line
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .collect();
            let clean = redact_urls_in_text(&clean);
            clean.chars().take(512).collect::<String>()
        })
        .collect();
    lines.reverse();
    lines.truncate(6);
    lines.reverse();
    let mut detail = lines.join(" | ");
    if source.truncated {
        detail.push_str(" [output truncated]");
    }
    if detail.is_empty() {
        "no diagnostic output".into()
    } else {
        detail.chars().take(2048).collect()
    }
}

pub(crate) fn redact_urls_in_text(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(relative) = next_url_offset(&lower[cursor..]) {
        let start = cursor + relative;
        output.push_str(&text[cursor..start]);
        let rest = &text[start..];
        let end = rest
            .find(|ch: char| ch.is_whitespace() || matches!(ch, '"' | '\'' | '<' | '>' | '`'))
            .unwrap_or(rest.len());
        output.push_str(&redacted_url(&rest[..end]));
        cursor = start + end;
    }
    output.push_str(&text[cursor..]);
    output
}

fn next_url_offset(text: &str) -> Option<usize> {
    let http = text.find("http://");
    let https = text.find("https://");
    let magnet = text.find("magnet:?");
    [http, https, magnet].into_iter().flatten().min()
}

fn terminate(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_details_redact_url_credentials_queries_and_fragments() {
        let stderr = Capture {
            data: b"ERROR HTTPS://user:password@media.example.com/private?token=first#part HTTP://media.example.com/other?token=second http://[::1]:8090/private?token=third"
                .to_vec(),
            ..Capture::default()
        };
        let detail = failure_detail(&stderr, &Capture::default());
        assert!(!detail.contains("password"));
        assert!(!detail.contains("first"));
        assert!(!detail.contains("second"));
        assert!(!detail.contains("third"));
        assert!(!detail.contains("/private"));
        assert!(detail.contains("media.example.com"));
        assert!(detail.contains("[::1]:8090"));
        assert_eq!(detail.matches("<redacted>").count(), 3);
    }
}

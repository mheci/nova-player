//! UI-free classification of playback failures into actions a front end can offer.
//!
//! Nothing here runs an engine, opens a file, or touches the network. Callers
//! pass in an error message (or a typed `EngineError`/`ProbeError`) and an
//! injected clock for repeat suppression.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::engine::{EngineError, EngineErrorKind, EngineErrorSeverity};
use crate::probe::{redact_urls_in_text as redact_media_urls, ProbeError, ProbeErrorKind};

/// Maximum characters kept from the original error detail.
pub const MAX_DETAIL_LEN: usize = 512;
/// Maximum characters in a user-facing body.
pub const MAX_BODY_LEN: usize = 640;
/// Maximum number of distinct issues tracked for repeat suppression.
pub const MAX_TRACKED_ISSUES: usize = 64;

/// The failure category, independent of any UI widget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlaybackIssueKind {
    MpvMissing,
    MpvFailed,
    MpvExit,
    FfmpegMissing,
    UnsupportedCodec,
    UnsupportedContainer,
    CorruptFile,
    NetworkAuth,
    NetworkForbidden,
    NetworkNotFound,
    NetworkTimeout,
    NetworkDns,
    NetworkTls,
    NetworkFailure,
    Offline,
    MagnetUnavailable,
    TorrentUnavailable,
    YtdlpMissing,
    YtdlpFailed,
    AudioDeviceFailure,
    Drm,
    DiskPermission,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IssueSeverity {
    Warning,
    Error,
}

impl IssueSeverity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// A dependency a user can install, with a fixed, trusted documentation link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dependency {
    Mpv,
    Ffmpeg,
    Ytdlp,
    Rqbit,
}

impl Dependency {
    pub fn label(self) -> &'static str {
        match self {
            Self::Mpv => "mpv",
            Self::Ffmpeg => "FFmpeg",
            Self::Ytdlp => "yt-dlp",
            Self::Rqbit => "rqbit",
        }
    }

    pub fn install_url(self) -> &'static str {
        match self {
            Self::Mpv => "https://mpv.io/installation/",
            Self::Ffmpeg => "https://ffmpeg.org/download.html",
            Self::Ytdlp => "https://github.com/yt-dlp/yt-dlp#installation",
            Self::Rqbit => "https://github.com/ikatson/rqbit",
        }
    }
}

/// One recovery step. The front end decides how each is presented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryAction {
    SwitchEngine,
    ChooseAnotherFile,
    OpenSettings,
    InstallDependency(Dependency),
    Retry,
    CheckNetwork,
    CopyDiagnostics,
}

/// A classified, sanitized failure ready for display or logging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackIssue {
    kind: PlaybackIssueKind,
    severity: IssueSeverity,
    detail: String,
    title: String,
    body: String,
    actions: Vec<RecoveryAction>,
    ask_once_fallback: bool,
}

impl PlaybackIssue {
    fn new(kind: PlaybackIssueKind, severity: IssueSeverity, detail: String) -> Self {
        let title = title_for(kind).to_owned();
        let body = sanitize(&format!("{}: {}", hint_for(kind), detail), MAX_BODY_LEN);
        let actions = actions_for(kind);
        let ask_once_fallback = matches!(
            kind,
            PlaybackIssueKind::MpvMissing
                | PlaybackIssueKind::MpvFailed
                | PlaybackIssueKind::MpvExit
                | PlaybackIssueKind::FfmpegMissing
                | PlaybackIssueKind::UnsupportedCodec
                | PlaybackIssueKind::UnsupportedContainer
        );
        Self {
            kind,
            severity,
            detail,
            title,
            body,
            actions,
            ask_once_fallback,
        }
    }

    pub fn kind(&self) -> PlaybackIssueKind {
        self.kind
    }

    pub fn severity(&self) -> IssueSeverity {
        self.severity
    }

    /// The original message after URL/credential redaction and sanitization.
    pub fn detail(&self) -> &str {
        &self.detail
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn body(&self) -> &str {
        &self.body
    }

    pub fn actions(&self) -> &[RecoveryAction] {
        &self.actions
    }

    /// Whether a one-time "try the other engine?" prompt makes sense here.
    pub fn ask_once_fallback(&self) -> bool {
        self.ask_once_fallback
    }

    /// A bounded, copyable line for diagnostics.
    pub fn diagnostics(&self) -> String {
        format!(
            "[{}] {:?}: {}",
            self.severity.label(),
            self.kind,
            self.detail
        )
    }
}

/// Classify an error string. The message is redacted before classification.
pub fn classify(message: &str) -> PlaybackIssue {
    let detail = safe_detail(message);
    PlaybackIssue::new(
        classify_text(&detail.to_ascii_lowercase()),
        IssueSeverity::Error,
        detail,
    )
}

impl From<&EngineError> for PlaybackIssue {
    fn from(error: &EngineError) -> Self {
        let detail = safe_detail(&error.message);
        let lower = detail.to_ascii_lowercase();
        let kind = match classify_text(&lower) {
            PlaybackIssueKind::Unknown => typed_engine_kind(error.kind),
            kind => kind,
        };
        let severity = match error.severity {
            EngineErrorSeverity::Fatal => IssueSeverity::Error,
            EngineErrorSeverity::Recoverable => IssueSeverity::Warning,
        };
        PlaybackIssue::new(kind, severity, detail)
    }
}

impl From<EngineError> for PlaybackIssue {
    fn from(error: EngineError) -> Self {
        Self::from(&error)
    }
}

impl From<&ProbeError> for PlaybackIssue {
    fn from(error: &ProbeError) -> Self {
        let detail = safe_detail(&error.message);
        let lower = detail.to_ascii_lowercase();
        let kind = match classify_text(&lower) {
            PlaybackIssueKind::Unknown => typed_probe_kind(error.kind),
            kind => kind,
        };
        PlaybackIssue::new(kind, IssueSeverity::Error, detail)
    }
}

impl From<ProbeError> for PlaybackIssue {
    fn from(error: ProbeError) -> Self {
        Self::from(&error)
    }
}

fn typed_engine_kind(kind: EngineErrorKind) -> PlaybackIssueKind {
    match kind {
        EngineErrorKind::Dependency => PlaybackIssueKind::FfmpegMissing,
        EngineErrorKind::Io => PlaybackIssueKind::DiskPermission,
        EngineErrorKind::Unsupported => PlaybackIssueKind::UnsupportedContainer,
        EngineErrorKind::NoStreams => PlaybackIssueKind::UnsupportedContainer,
        EngineErrorKind::Corrupt | EngineErrorKind::Read | EngineErrorKind::Decode => {
            PlaybackIssueKind::CorruptFile
        }
        EngineErrorKind::AudioOutput => PlaybackIssueKind::AudioDeviceFailure,
        EngineErrorKind::Timeout => PlaybackIssueKind::NetworkTimeout,
        EngineErrorKind::UrlExpired => PlaybackIssueKind::NetworkAuth,
        EngineErrorKind::HttpNotFound => PlaybackIssueKind::NetworkNotFound,
        EngineErrorKind::Network => PlaybackIssueKind::NetworkFailure,
        EngineErrorKind::Tls => PlaybackIssueKind::NetworkTls,
        EngineErrorKind::VideoGeometry
        | EngineErrorKind::SeekRestart
        | EngineErrorKind::Duration
        | EngineErrorKind::Pipeline => PlaybackIssueKind::Unknown,
    }
}

fn typed_probe_kind(kind: ProbeErrorKind) -> PlaybackIssueKind {
    match kind {
        ProbeErrorKind::Dependency => PlaybackIssueKind::FfmpegMissing,
        ProbeErrorKind::Spawn | ProbeErrorKind::Io => PlaybackIssueKind::DiskPermission,
        ProbeErrorKind::Timeout => PlaybackIssueKind::NetworkTimeout,
        ProbeErrorKind::InvalidMedia | ProbeErrorKind::InvalidMetadata => {
            PlaybackIssueKind::CorruptFile
        }
        ProbeErrorKind::NoStreams => PlaybackIssueKind::UnsupportedContainer,
        ProbeErrorKind::Unsupported => PlaybackIssueKind::UnsupportedContainer,
        ProbeErrorKind::VideoGeometry => PlaybackIssueKind::Unknown,
        ProbeErrorKind::HttpForbidden => PlaybackIssueKind::NetworkForbidden,
        ProbeErrorKind::HttpNotFound => PlaybackIssueKind::NetworkNotFound,
        ProbeErrorKind::Network => PlaybackIssueKind::NetworkFailure,
        ProbeErrorKind::Tls => PlaybackIssueKind::NetworkTls,
    }
}

fn has_any(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| text.contains(needle))
}

/// Ordered heuristics: specific tools and sources before generic network/media wording.
fn classify_text(lower: &str) -> PlaybackIssueKind {
    if has_any(
        lower,
        &[
            "mpv.exe not found",
            "mpv.exe was not found",
            "mpv was not found",
            "install mpv",
        ],
    ) {
        PlaybackIssueKind::MpvMissing
    } else if lower.contains("mpv exited")
        || (lower.contains("mpv") && lower.contains("ipc pipe appeared"))
    {
        PlaybackIssueKind::MpvExit
    } else if lower.contains("mpv")
        && has_any(
            lower,
            &[
                "could not start",
                "ipc clone failed",
                "lua script configuration",
                "needs a valid video window",
            ],
        )
    {
        PlaybackIssueKind::MpvFailed
    } else if lower.contains("yt-dlp")
        && has_any(lower, &["not found", "winget install", "set nova_ytdlp"])
    {
        PlaybackIssueKind::YtdlpMissing
    } else if lower.contains("yt-dlp")
        && has_any(
            lower,
            &[
                "could not start",
                "invalid metadata",
                "metadata",
                "stdout did not close",
                "stderr did not close",
                "could not monitor",
                "could not read",
                "disabled in settings",
            ],
        )
    {
        PlaybackIssueKind::YtdlpFailed
    } else if has_any(
        lower,
        &[
            "ffmpeg was not found",
            "install ffmpeg",
            "ffmpeg executable",
            "ffprobe executable",
            "could not start ffmpeg",
            "valid executable and nova has permission",
        ],
    ) {
        PlaybackIssueKind::FfmpegMissing
    } else if lower.contains("rqbit") {
        PlaybackIssueKind::TorrentUnavailable
    } else if lower.contains("magnet")
        || has_any(
            lower,
            &[
                "torrent has no",
                "torrent metadata",
                "torrent was not added",
            ],
        )
    {
        PlaybackIssueKind::MagnetUnavailable
    } else if has_any(
        lower,
        &[
            "drm",
            "widevine",
            "playready",
            "protected content",
            "encrypted media",
        ],
    ) {
        PlaybackIssueKind::Drm
    } else if has_any(
        lower,
        &[
            "no audio output device",
            "audio output",
            "audio device",
            "rodio",
        ],
    ) {
        PlaybackIssueKind::AudioDeviceFailure
    } else if has_any(
        lower,
        &[
            "permission denied",
            "access is denied",
            "no space left",
            "disk full",
            "read-only",
            "not executable",
            "localappdata is not set",
            "create torrent cache",
            "reserve torrent port",
        ],
    ) {
        PlaybackIssueKind::DiskPermission
    } else if has_any(
        lower,
        &[
            "offline",
            "network is unreachable",
            "host is unreachable",
            "not connected",
        ],
    ) {
        PlaybackIssueKind::Offline
    } else if has_any(
        lower,
        &[
            "could not resolve",
            "failed to resolve",
            "name or service not known",
            "no such host",
            "dns",
        ],
    ) {
        PlaybackIssueKind::NetworkDns
    } else if has_any(lower, &["tls", "ssl", "certificate", "handshake"]) {
        PlaybackIssueKind::NetworkTls
    } else if has_any(lower, &["403", "forbidden"]) {
        PlaybackIssueKind::NetworkForbidden
    } else if has_any(
        lower,
        &[
            "401",
            "unauthorized",
            "authentication",
            "url expired",
            "invalid credentials",
        ],
    ) {
        PlaybackIssueKind::NetworkAuth
    } else if lower.contains("404")
        || (lower.contains("not found") && has_any(lower, &["http", "url", "server"]))
    {
        PlaybackIssueKind::NetworkNotFound
    } else if has_any(lower, &["timeout", "timed out", "did not start"]) {
        PlaybackIssueKind::NetworkTimeout
    } else if has_any(
        lower,
        &[
            "connection refused",
            "connection reset",
            "could not connect",
            "failed to connect",
            "network",
            "socket",
            "unreachable",
        ],
    ) {
        PlaybackIssueKind::NetworkFailure
    } else if has_any(
        lower,
        &[
            "unknown decoder",
            "unsupported codec",
            "codec not supported",
            "no decoder",
            "unsupported pixel format",
            "unsupported video rotation",
            "unsupported audio format",
        ],
    ) {
        PlaybackIssueKind::UnsupportedCodec
    } else if has_any(
        lower,
        &[
            "unsupported format",
            "unknown format",
            "moov atom not found",
            "no playable streams",
            "no audio or video streams",
            "invalid container",
        ],
    ) {
        PlaybackIssueKind::UnsupportedContainer
    } else if has_any(
        lower,
        &[
            "corrupt",
            "invalid media",
            "invalid metadata",
            "invalid data found",
            "malformed",
            "truncated",
        ],
    ) {
        PlaybackIssueKind::CorruptFile
    } else {
        PlaybackIssueKind::Unknown
    }
}

fn title_for(kind: PlaybackIssueKind) -> &'static str {
    match kind {
        PlaybackIssueKind::MpvMissing => "mpv is not installed",
        PlaybackIssueKind::MpvFailed => "mpv could not start",
        PlaybackIssueKind::MpvExit => "mpv stopped unexpectedly",
        PlaybackIssueKind::FfmpegMissing => "FFmpeg is not available",
        PlaybackIssueKind::UnsupportedCodec => "Codec is not supported",
        PlaybackIssueKind::UnsupportedContainer => "File format is not supported",
        PlaybackIssueKind::CorruptFile => "File cannot be read",
        PlaybackIssueKind::NetworkAuth => "Access to the source was denied",
        PlaybackIssueKind::NetworkForbidden => "Access to the source was denied",
        PlaybackIssueKind::NetworkNotFound => "Source was not found",
        PlaybackIssueKind::NetworkTimeout => "The source did not respond",
        PlaybackIssueKind::NetworkDns => "The server address could not be resolved",
        PlaybackIssueKind::NetworkTls => "Secure connection failed",
        PlaybackIssueKind::NetworkFailure => "Network error",
        PlaybackIssueKind::Offline => "You appear to be offline",
        PlaybackIssueKind::MagnetUnavailable => "Magnet has no playable source",
        PlaybackIssueKind::TorrentUnavailable => "Torrent service is unavailable",
        PlaybackIssueKind::YtdlpMissing => "yt-dlp is not installed",
        PlaybackIssueKind::YtdlpFailed => "Could not resolve the online video",
        PlaybackIssueKind::AudioDeviceFailure => "Audio output is unavailable",
        PlaybackIssueKind::Drm => "Protected content cannot be played",
        PlaybackIssueKind::DiskPermission => "Storage access failed",
        PlaybackIssueKind::Unknown => "Playback failed",
    }
}

fn hint_for(kind: PlaybackIssueKind) -> &'static str {
    match kind {
        PlaybackIssueKind::MpvMissing => "Install mpv or use the native engine",
        PlaybackIssueKind::MpvFailed => "Check mpv settings or use the native engine",
        PlaybackIssueKind::MpvExit => "Retry or use the native engine",
        PlaybackIssueKind::FfmpegMissing => "Install FFmpeg and ffprobe or use mpv",
        PlaybackIssueKind::UnsupportedCodec => "Try another engine or a different file",
        PlaybackIssueKind::UnsupportedContainer => "Try another engine or a different file",
        PlaybackIssueKind::CorruptFile => "Try another file or re-download this one",
        PlaybackIssueKind::NetworkAuth => "Refresh the source or its credentials",
        PlaybackIssueKind::NetworkForbidden => "Refresh the source or its credentials",
        PlaybackIssueKind::NetworkNotFound => "Refresh the source and retry",
        PlaybackIssueKind::NetworkTimeout => "Check the server and retry",
        PlaybackIssueKind::NetworkDns => "Check DNS and your connection",
        PlaybackIssueKind::NetworkTls => "Check the system clock and certificates",
        PlaybackIssueKind::NetworkFailure => "Check the connection and retry",
        PlaybackIssueKind::Offline => "Reconnect and retry",
        PlaybackIssueKind::MagnetUnavailable => "Try another magnet or check peers",
        PlaybackIssueKind::TorrentUnavailable => "Install rqbit or retry",
        PlaybackIssueKind::YtdlpMissing => "Install yt-dlp or set its path in Settings",
        PlaybackIssueKind::YtdlpFailed => "Retry or update yt-dlp",
        PlaybackIssueKind::AudioDeviceFailure => "Check the audio device or disable audio",
        PlaybackIssueKind::Drm => "Choose a file without protected content",
        PlaybackIssueKind::DiskPermission => "Check file permissions and free space",
        PlaybackIssueKind::Unknown => "Retry and copy diagnostics if it persists",
    }
}

fn actions_for(kind: PlaybackIssueKind) -> Vec<RecoveryAction> {
    use RecoveryAction as A;
    match kind {
        PlaybackIssueKind::MpvMissing => vec![
            A::InstallDependency(Dependency::Mpv),
            A::OpenSettings,
            A::SwitchEngine,
            A::CopyDiagnostics,
        ],
        PlaybackIssueKind::MpvFailed | PlaybackIssueKind::MpvExit => vec![
            A::Retry,
            A::SwitchEngine,
            A::OpenSettings,
            A::CopyDiagnostics,
        ],
        PlaybackIssueKind::FfmpegMissing => vec![
            A::InstallDependency(Dependency::Ffmpeg),
            A::SwitchEngine,
            A::OpenSettings,
            A::CopyDiagnostics,
        ],
        PlaybackIssueKind::UnsupportedCodec | PlaybackIssueKind::UnsupportedContainer => vec![
            A::ChooseAnotherFile,
            A::SwitchEngine,
            A::OpenSettings,
            A::CopyDiagnostics,
        ],
        PlaybackIssueKind::CorruptFile => {
            vec![A::ChooseAnotherFile, A::Retry, A::CopyDiagnostics]
        }
        PlaybackIssueKind::NetworkAuth | PlaybackIssueKind::NetworkForbidden => {
            vec![
                A::Retry,
                A::CheckNetwork,
                A::OpenSettings,
                A::CopyDiagnostics,
            ]
        }
        PlaybackIssueKind::NetworkNotFound => vec![
            A::Retry,
            A::ChooseAnotherFile,
            A::CheckNetwork,
            A::CopyDiagnostics,
        ],
        PlaybackIssueKind::NetworkTimeout => {
            vec![A::Retry, A::CheckNetwork, A::CopyDiagnostics]
        }
        PlaybackIssueKind::NetworkDns
        | PlaybackIssueKind::NetworkTls
        | PlaybackIssueKind::NetworkFailure
        | PlaybackIssueKind::Offline => {
            vec![A::CheckNetwork, A::Retry, A::CopyDiagnostics]
        }
        PlaybackIssueKind::MagnetUnavailable => vec![
            A::Retry,
            A::ChooseAnotherFile,
            A::CheckNetwork,
            A::CopyDiagnostics,
        ],
        PlaybackIssueKind::TorrentUnavailable => vec![
            A::InstallDependency(Dependency::Rqbit),
            A::Retry,
            A::OpenSettings,
            A::CopyDiagnostics,
        ],
        PlaybackIssueKind::YtdlpMissing => vec![
            A::InstallDependency(Dependency::Ytdlp),
            A::OpenSettings,
            A::Retry,
            A::CopyDiagnostics,
        ],
        PlaybackIssueKind::YtdlpFailed => {
            vec![
                A::Retry,
                A::CheckNetwork,
                A::OpenSettings,
                A::CopyDiagnostics,
            ]
        }
        PlaybackIssueKind::AudioDeviceFailure => {
            vec![A::OpenSettings, A::Retry, A::CopyDiagnostics]
        }
        PlaybackIssueKind::Drm => vec![A::ChooseAnotherFile, A::CopyDiagnostics],
        PlaybackIssueKind::DiskPermission => {
            vec![A::OpenSettings, A::ChooseAnotherFile, A::CopyDiagnostics]
        }
        PlaybackIssueKind::Unknown => {
            vec![A::Retry, A::OpenSettings, A::CopyDiagnostics]
        }
    }
}

/// Suppress identical issues repeated inside a window. Time is supplied by the
/// caller so the UI (and tests) own the clock.
#[derive(Debug)]
pub struct IssueTracker {
    window: Duration,
    seen: HashMap<(PlaybackIssueKind, IssueSeverity, String), Instant>,
}

impl IssueTracker {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            seen: HashMap::new(),
        }
    }

    /// Returns true only when this issue has not been shown recently.
    pub fn should_show(&mut self, issue: &PlaybackIssue, now: Instant) -> bool {
        self.seen.retain(|_, at| {
            now.checked_duration_since(*at)
                .is_some_and(|age| age < self.window)
        });
        // shortcut: at capacity, forget older issues rather than grow without bound.
        if self.seen.len() >= MAX_TRACKED_ISSUES {
            self.seen.clear();
        }
        let key = (issue.kind(), issue.severity(), issue.detail().to_owned());
        if self.seen.contains_key(&key) {
            return false;
        }
        self.seen.insert(key, now);
        true
    }

    pub fn clear(&mut self) {
        self.seen.clear();
    }
}

/// Redact network URLs (including magnets) and credentials, then bound and clean.
fn safe_detail(raw: &str) -> String {
    let with_magnets = crate::ytdlp::redact_urls_in_text(raw);
    let with_media_urls = redact_media_urls(&with_magnets);
    let with_net_urls = crate::net_webdav::redact_net_urls_in_text(&with_media_urls);
    sanitize(&scrub_credentials(&with_net_urls), MAX_DETAIL_LEN)
}

/// Remove standalone `password=…`/`Bearer …` values that URL redaction misses.
fn scrub_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut skip_bearer = false;
    for token in text.split_whitespace() {
        if skip_bearer {
            out.push_str(" <redacted>");
            skip_bearer = false;
            continue;
        }
        if token.eq_ignore_ascii_case("bearer") {
            out.push_str(" Bearer <redacted>");
            skip_bearer = true;
            continue;
        }
        if let Some((name, _)) = token.split_once('=') {
            let key = name
                .trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
                .to_ascii_lowercase();
            if has_any(
                &key,
                &[
                    "password",
                    "passwd",
                    "secret",
                    "token",
                    "api_key",
                    "apikey",
                    "authorization",
                ],
            ) {
                out.push(' ');
                out.push_str(name);
                out.push_str("=<redacted>");
                continue;
            }
        }
        out.push(' ');
        out.push_str(token);
    }
    out.trim().to_owned()
}

/// Collapse whitespace, drop control characters and bound the character count.
fn sanitize(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut count = 0;
    let mut last_space = false;
    for ch in text.chars() {
        if count == max {
            break;
        }
        let ch = if ch.is_control() { ' ' } else { ch };
        if ch.is_whitespace() {
            if !last_space && !out.is_empty() {
                out.push(' ');
                count += 1;
            }
            last_space = true;
        } else {
            out.push(ch);
            count += 1;
            last_space = false;
        }
    }
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_each_text_surface() {
        let cases: &[(&str, PlaybackIssueKind)] = &[
            (
                "mpv backend selected but mpv.exe was not found (install mpv or set its path in Settings)",
                PlaybackIssueKind::MpvMissing,
            ),
            (
                "could not start C:\\mpv.exe: access denied",
                PlaybackIssueKind::MpvFailed,
            ),
            (
                "mpv exited unexpectedly",
                PlaybackIssueKind::MpvExit,
            ),
            (
                "ffmpeg was not found; install FFmpeg or use the mpv backend",
                PlaybackIssueKind::FfmpegMissing,
            ),
            (
                "unknown decoder for codec hevc",
                PlaybackIssueKind::UnsupportedCodec,
            ),
            (
                "unsupported format: invalid container",
                PlaybackIssueKind::UnsupportedContainer,
            ),
            (
                "invalid data found when processing input",
                PlaybackIssueKind::CorruptFile,
            ),
            (
                "server returned 401 unauthorized",
                PlaybackIssueKind::NetworkAuth,
            ),
            (
                "HTTP error 403 forbidden",
                PlaybackIssueKind::NetworkForbidden,
            ),
            (
                "server returned 404 not found",
                PlaybackIssueKind::NetworkNotFound,
            ),
            ("connection timed out", PlaybackIssueKind::NetworkTimeout),
            (
                "could not resolve host media.example",
                PlaybackIssueKind::NetworkDns,
            ),
            (
                "TLS certificate verify failed",
                PlaybackIssueKind::NetworkTls,
            ),
            (
                "connection refused by media.example",
                PlaybackIssueKind::NetworkFailure,
            ),
            (
                "you appear to be offline; network is unreachable",
                PlaybackIssueKind::Offline,
            ),
            (
                "magnet has no media files",
                PlaybackIssueKind::MagnetUnavailable,
            ),
            (
                "rqbit.exe was not found. Install it next to nova-player.exe or set NOVA_RQBIT.",
                PlaybackIssueKind::TorrentUnavailable,
            ),
            (
                "yt-dlp was not found. Install it with `winget install yt-dlp`",
                PlaybackIssueKind::YtdlpMissing,
            ),
            (
                "yt-dlp returned invalid metadata JSON: expected value",
                PlaybackIssueKind::YtdlpFailed,
            ),
            (
                "no audio output device is available; check Windows audio output",
                PlaybackIssueKind::AudioDeviceFailure,
            ),
            (
                "this stream has_drm=true and is protected content",
                PlaybackIssueKind::Drm,
            ),
            (
                "create torrent cache: access is denied",
                PlaybackIssueKind::DiskPermission,
            ),
        ];
        for (message, expected) in cases {
            assert_eq!(classify(message).kind(), *expected, "{message}");
        }
    }

    #[test]
    fn classifies_typed_engine_errors_and_severity() {
        let engine_error = EngineError {
            severity: EngineErrorSeverity::Fatal,
            kind: EngineErrorKind::Dependency,
            message: "could not start FFmpeg decode: FFmpeg was not found".into(),
        };
        let issue = PlaybackIssue::from(&engine_error);
        assert_eq!(issue.kind(), PlaybackIssueKind::FfmpegMissing);
        assert_eq!(issue.severity(), IssueSeverity::Error);

        let warning = EngineError {
            severity: EngineErrorSeverity::Recoverable,
            kind: EngineErrorKind::Duration,
            message: "duration is unknown for live source".into(),
        };
        let issue = PlaybackIssue::from(warning);
        assert_eq!(issue.kind(), PlaybackIssueKind::Unknown);
        assert_eq!(issue.severity(), IssueSeverity::Warning);

        let typed_only = EngineError {
            severity: EngineErrorSeverity::Fatal,
            kind: EngineErrorKind::Tls,
            message: "upstream failure".into(),
        };
        assert_eq!(
            PlaybackIssue::from(typed_only).kind(),
            PlaybackIssueKind::NetworkTls
        );
    }

    #[test]
    fn classifies_typed_probe_errors() {
        let cases: &[(ProbeErrorKind, &str, PlaybackIssueKind)] = &[
            (
                ProbeErrorKind::Dependency,
                "ffprobe version check failed",
                PlaybackIssueKind::FfmpegMissing,
            ),
            (
                ProbeErrorKind::InvalidMedia,
                "bad file header",
                PlaybackIssueKind::CorruptFile,
            ),
            (
                ProbeErrorKind::Unsupported,
                "unsupported codec",
                PlaybackIssueKind::UnsupportedCodec,
            ),
            (
                ProbeErrorKind::NoStreams,
                "no streams",
                PlaybackIssueKind::UnsupportedContainer,
            ),
            (
                ProbeErrorKind::HttpForbidden,
                "403",
                PlaybackIssueKind::NetworkForbidden,
            ),
            (
                ProbeErrorKind::HttpNotFound,
                "404",
                PlaybackIssueKind::NetworkNotFound,
            ),
            (
                ProbeErrorKind::Network,
                "could not resolve host",
                PlaybackIssueKind::NetworkDns,
            ),
            (
                ProbeErrorKind::Tls,
                "certificate failed",
                PlaybackIssueKind::NetworkTls,
            ),
            (
                ProbeErrorKind::Timeout,
                "timeout",
                PlaybackIssueKind::NetworkTimeout,
            ),
            (
                ProbeErrorKind::Io,
                "access is denied",
                PlaybackIssueKind::DiskPermission,
            ),
        ];
        for (kind, message, expected) in cases {
            let error = ProbeError {
                kind: *kind,
                message: (*message).to_owned(),
            };
            assert_eq!(PlaybackIssue::from(&error).kind(), *expected, "{message}");
        }
    }

    #[test]
    fn redacts_urls_magnets_and_credentials_but_keeps_safe_detail() {
        let issue = classify(
            "GET https://alice:hunter2@media.test/private?token=abc#frag failed; \
             magnet:?xt=urn:btih:SECRETVALUE; sftp://bob:pw@host.test:22/private; \
             Authorization: Bearer BEARERSECRET password=hunter2",
        );
        let detail = issue.detail();
        for secret in [
            "hunter2",
            "abc#frag",
            "SECRETVALUE",
            "bob:pw",
            "BEARERSECRET",
            "/private",
        ] {
            assert!(!detail.contains(secret), "leaked {secret}: {detail}");
        }
        assert!(detail.contains("media.test"), "{detail}");
        assert!(detail.contains("host.test"), "{detail}");
        assert!(detail.contains("<redacted>"), "{detail}");
        assert!(issue.body().contains("media.test"), "{}", issue.body());
        assert!(issue.diagnostics().starts_with("[error] "));
        assert!(!issue.diagnostics().contains("hunter2"));
    }

    #[test]
    fn sanitizes_and_bounds_title_and_body() {
        let issue = classify(&format!(
            "ERROR\u{1b}[31m bad\n\tthing\u{0} {}",
            "x".repeat(MAX_DETAIL_LEN * 4)
        ));
        for text in [issue.body(), issue.detail(), issue.title()] {
            assert!(text.chars().all(|ch| !ch.is_control()), "{text}");
            assert!(text.chars().count() <= MAX_BODY_LEN, "{text}");
        }
        assert!(issue.detail().chars().count() <= MAX_DETAIL_LEN);
        assert!(issue.body().contains("ERROR"), "{}", issue.body());
        assert!(!issue.title().is_empty());
    }

    #[test]
    fn unknown_errors_have_conservative_actions() {
        let issue = classify("something unexpected happened");
        assert_eq!(issue.kind(), PlaybackIssueKind::Unknown);
        assert_eq!(issue.severity(), IssueSeverity::Error);
        assert_eq!(
            issue.actions(),
            &[
                RecoveryAction::Retry,
                RecoveryAction::OpenSettings,
                RecoveryAction::CopyDiagnostics,
            ]
        );
        assert!(!issue.ask_once_fallback());
        assert_eq!(classify("").kind(), PlaybackIssueKind::Unknown);
    }

    #[test]
    fn action_lists_and_fallback_eligibility_cover_every_kind() {
        use PlaybackIssueKind as K;
        use RecoveryAction as A;
        let cases: &[(K, bool, &[A])] = &[
            (
                K::MpvMissing,
                true,
                &[
                    A::InstallDependency(Dependency::Mpv),
                    A::OpenSettings,
                    A::SwitchEngine,
                    A::CopyDiagnostics,
                ],
            ),
            (
                K::MpvFailed,
                true,
                &[
                    A::Retry,
                    A::SwitchEngine,
                    A::OpenSettings,
                    A::CopyDiagnostics,
                ],
            ),
            (
                K::MpvExit,
                true,
                &[
                    A::Retry,
                    A::SwitchEngine,
                    A::OpenSettings,
                    A::CopyDiagnostics,
                ],
            ),
            (
                K::FfmpegMissing,
                true,
                &[
                    A::InstallDependency(Dependency::Ffmpeg),
                    A::SwitchEngine,
                    A::OpenSettings,
                    A::CopyDiagnostics,
                ],
            ),
            (
                K::UnsupportedCodec,
                true,
                &[
                    A::ChooseAnotherFile,
                    A::SwitchEngine,
                    A::OpenSettings,
                    A::CopyDiagnostics,
                ],
            ),
            (
                K::UnsupportedContainer,
                true,
                &[
                    A::ChooseAnotherFile,
                    A::SwitchEngine,
                    A::OpenSettings,
                    A::CopyDiagnostics,
                ],
            ),
            (
                K::CorruptFile,
                false,
                &[A::ChooseAnotherFile, A::Retry, A::CopyDiagnostics],
            ),
            (
                K::NetworkAuth,
                false,
                &[
                    A::Retry,
                    A::CheckNetwork,
                    A::OpenSettings,
                    A::CopyDiagnostics,
                ],
            ),
            (
                K::NetworkForbidden,
                false,
                &[
                    A::Retry,
                    A::CheckNetwork,
                    A::OpenSettings,
                    A::CopyDiagnostics,
                ],
            ),
            (
                K::NetworkNotFound,
                false,
                &[
                    A::Retry,
                    A::ChooseAnotherFile,
                    A::CheckNetwork,
                    A::CopyDiagnostics,
                ],
            ),
            (
                K::NetworkTimeout,
                false,
                &[A::Retry, A::CheckNetwork, A::CopyDiagnostics],
            ),
            (
                K::NetworkDns,
                false,
                &[A::CheckNetwork, A::Retry, A::CopyDiagnostics],
            ),
            (
                K::NetworkTls,
                false,
                &[A::CheckNetwork, A::Retry, A::CopyDiagnostics],
            ),
            (
                K::NetworkFailure,
                false,
                &[A::CheckNetwork, A::Retry, A::CopyDiagnostics],
            ),
            (
                K::Offline,
                false,
                &[A::CheckNetwork, A::Retry, A::CopyDiagnostics],
            ),
            (
                K::MagnetUnavailable,
                false,
                &[
                    A::Retry,
                    A::ChooseAnotherFile,
                    A::CheckNetwork,
                    A::CopyDiagnostics,
                ],
            ),
            (
                K::TorrentUnavailable,
                false,
                &[
                    A::InstallDependency(Dependency::Rqbit),
                    A::Retry,
                    A::OpenSettings,
                    A::CopyDiagnostics,
                ],
            ),
            (
                K::YtdlpMissing,
                false,
                &[
                    A::InstallDependency(Dependency::Ytdlp),
                    A::OpenSettings,
                    A::Retry,
                    A::CopyDiagnostics,
                ],
            ),
            (
                K::YtdlpFailed,
                false,
                &[
                    A::Retry,
                    A::CheckNetwork,
                    A::OpenSettings,
                    A::CopyDiagnostics,
                ],
            ),
            (
                K::AudioDeviceFailure,
                false,
                &[A::OpenSettings, A::Retry, A::CopyDiagnostics],
            ),
            (K::Drm, false, &[A::ChooseAnotherFile, A::CopyDiagnostics]),
            (
                K::DiskPermission,
                false,
                &[A::OpenSettings, A::ChooseAnotherFile, A::CopyDiagnostics],
            ),
            (
                K::Unknown,
                false,
                &[A::Retry, A::OpenSettings, A::CopyDiagnostics],
            ),
        ];
        for (kind, fallback, expected) in cases {
            let issue = PlaybackIssue::new(*kind, IssueSeverity::Error, "detail".to_owned());
            assert_eq!(issue.kind(), *kind);
            assert_eq!(issue.ask_once_fallback(), *fallback, "{kind:?}");
            assert_eq!(issue.actions(), *expected, "{kind:?}");
            assert!(issue.actions().contains(&A::CopyDiagnostics));
        }
    }

    #[test]
    fn tracker_suppresses_identical_issues_within_the_window() {
        let mut tracker = IssueTracker::new(Duration::from_secs(5));
        let start = Instant::now();
        let issue = classify("mpv exited unexpectedly");
        assert!(tracker.should_show(&issue, start));
        assert!(!tracker.should_show(&issue, start + Duration::from_secs(1)));
        assert!(tracker.should_show(&issue, start + Duration::from_secs(5)));
        assert!(!tracker.should_show(&issue, start + Duration::from_secs(5)));

        let changed = classify("mpv exited unexpectedly but with a new path");
        assert!(tracker.should_show(&changed, start + Duration::from_secs(5)));
        let other = classify("connection timed out");
        assert!(tracker.should_show(&other, start + Duration::from_secs(5)));
        tracker.clear();
        assert!(tracker.should_show(&issue, start + Duration::from_secs(5)));
    }

    #[test]
    fn tracker_is_bounded() {
        let mut tracker = IssueTracker::new(Duration::from_secs(60));
        let now = Instant::now();
        for n in 0..MAX_TRACKED_ISSUES * 2 {
            assert!(tracker.should_show(&classify(&format!("odd failure {n}")), now));
        }
        assert!(tracker.seen.len() <= MAX_TRACKED_ISSUES);
    }
}

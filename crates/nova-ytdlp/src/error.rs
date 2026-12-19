//! Typed, log-safe failures from the provider bridge.

use std::fmt;
use std::io;

/// A yt-dlp or provider-bridge failure.
///
/// No variant contains a URL, query string, cookie, header value or API key.
/// `Exit::detail` is already redacted and truncated; it is safe to log.
#[derive(Debug)]
#[non_exhaustive]
pub enum YtdlpError {
    /// The input is not a single `http`/`https` URL.
    UnsupportedUrl,
    /// yt-dlp could not be found.
    ProgramNotFound,
    /// The configured program is not a usable executable.
    InvalidProgram(&'static str),
    /// The options are not valid.
    InvalidOptions(&'static str),
    /// The configured Netscape cookie file does not exist.
    CookieFileMissing,
    /// The caller cancelled the operation.
    Cancelled,
    /// The process did not finish before the configured deadline.
    Timeout,
    /// The process could not be started or its pipes could not be read.
    Io(io::ErrorKind),
    /// yt-dlp exited with a non-zero status.
    Exit {
        /// Process exit code, or `None` when terminated by a signal.
        code: Option<i32>,
        /// Redacted, truncated tail of stderr/stdout.
        detail: String,
    },
    /// JSON output exceeded the configured cap.
    OutputTooLarge,
    /// JSON output was not valid UTF-8.
    InvalidUtf8,
    /// JSON output was not valid JSON.
    InvalidJson,
    /// JSON was valid but a required structural field was wrong.
    InvalidMetadata(&'static str),
    /// The URL resolved to a playlist or multi-entry result.
    PlaylistUnsupported,
    /// The stream is scheduled and not live yet.
    Upcoming,
    /// The video is private, members-only, removed or otherwise unavailable.
    Unavailable,
    /// No direct, unencrypted HTTP(S) format remains.
    NoPlayableFormats,
    /// The only usable formats are DRM-protected.
    DrmProtected,
    /// No audio-only format exists for `FormatSelection::AudioOnly`.
    NoAudioFormat,
    /// The exact format ID is not in the metadata.
    FormatNotFound,
    /// The exact format exists but cannot be played directly.
    FormatUnavailable,
    /// The exact format has no audio.
    FormatHasNoAudio,
    /// No video format is at or below the requested height.
    NoFormatAtHeight,
}

impl fmt::Display for YtdlpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedUrl => {
                f.write_str("unsupported URL: enter a single http:// or https:// media URL")
            }
            Self::ProgramNotFound => {
                f.write_str("yt-dlp was not found; install it or configure its executable path")
            }
            Self::InvalidProgram(reason) => write!(f, "invalid yt-dlp executable: {reason}"),
            Self::InvalidOptions(reason) => write!(f, "invalid yt-dlp options: {reason}"),
            Self::CookieFileMissing => {
                f.write_str("the configured yt-dlp cookie file does not exist")
            }
            Self::Cancelled => f.write_str("yt-dlp operation cancelled"),
            Self::Timeout => f.write_str("yt-dlp did not finish before the timeout"),
            Self::Io(kind) => write!(f, "yt-dlp process I/O failed: {kind}"),
            Self::Exit { code, detail } => match code {
                Some(code) => write!(f, "yt-dlp failed (exit code {code}): {detail}"),
                None => write!(f, "yt-dlp failed (terminated by signal): {detail}"),
            },
            Self::OutputTooLarge => f.write_str("yt-dlp output exceeded the size limit"),
            Self::InvalidUtf8 => f.write_str("yt-dlp output was not valid UTF-8"),
            Self::InvalidJson => f.write_str("yt-dlp returned invalid metadata JSON"),
            Self::InvalidMetadata(field) => {
                write!(f, "yt-dlp metadata has an invalid {field} field")
            }
            Self::PlaylistUnsupported => {
                f.write_str("yt-dlp returned a playlist; open a single video URL instead")
            }
            Self::Upcoming => f.write_str("this video is a scheduled or upcoming stream"),
            Self::Unavailable => {
                f.write_str("this video is not available (private, members-only or removed)")
            }
            Self::NoPlayableFormats => f.write_str(
                "yt-dlp exposed no direct HTTP(S) audio/video formats for pure-Rust playback",
            ),
            Self::DrmProtected => {
                f.write_str("the available formats are DRM-protected and cannot be played")
            }
            Self::NoAudioFormat => f.write_str("no audio-only format is available"),
            Self::FormatNotFound => f.write_str("the selected yt-dlp format is not available"),
            Self::FormatUnavailable => {
                f.write_str("the selected yt-dlp format cannot be played directly")
            }
            Self::FormatHasNoAudio => f.write_str("the selected yt-dlp format has no audio track"),
            Self::NoFormatAtHeight => {
                f.write_str("no playable video format is at or below the requested height")
            }
        }
    }
}

impl std::error::Error for YtdlpError {}

impl YtdlpError {
    /// Whether this error came from an explicit cancellation.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

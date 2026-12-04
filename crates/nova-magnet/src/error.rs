//! Errors safe to log: no magnet, tracker, file path, or remote URL is stored.

use nova_source::SourceError;
use std::fmt;

/// Failure while opening or streaming a magnet.
#[derive(Debug)]
pub enum MagnetError {
    /// The input is not a magnet with a usable btih topic.
    InvalidMagnet(&'static str),
    /// Metadata resolution or rqbit API failure, reduced to a category.
    Backend(&'static str),
    /// The backend returned no files, or the requested file is not selectable.
    NoSuchFile,
    /// A byte source failed. `SourceError` never carries a URL or path.
    Source(SourceError),
    /// The container could not be opened or demuxed.
    Media(nova_media::MediaError),
    /// The download ended before the file's declared length.
    ShortStream { expected: u64, received: u64 },
    /// The session has not resolved metadata yet.
    NotResolved,
    /// The download was cancelled.
    Cancelled,
}

impl MagnetError {
    /// Stable, log-safe category for a failure.
    pub fn category(&self) -> &'static str {
        match self {
            Self::InvalidMagnet(_) => "invalid magnet",
            Self::Backend(_) => "rqbit backend error",
            Self::NoSuchFile => "unknown file",
            Self::Source(_) => "byte source error",
            Self::Media(_) => "media error",
            Self::ShortStream { .. } => "short stream",
            Self::NotResolved => "metadata not resolved",
            Self::Cancelled => "cancelled",
        }
    }
}

impl fmt::Display for MagnetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidMagnet(reason) => write!(f, "invalid magnet: {reason}"),
            Self::Backend(reason) => write!(f, "rqbit backend error: {reason}"),
            Self::NoSuchFile => f.write_str("file is not in the resolved torrent"),
            Self::Source(error) => write!(f, "byte source: {error}"),
            Self::Media(error) => write!(f, "media: {error}"),
            Self::ShortStream { expected, received } => {
                write!(f, "stream ended at {received} of {expected} bytes")
            }
            Self::NotResolved => f.write_str("magnet metadata has not resolved"),
            Self::Cancelled => f.write_str("download cancelled"),
        }
    }
}

impl std::error::Error for MagnetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source(error) => Some(error),
            Self::Media(error) => Some(error),
            _ => None,
        }
    }
}

impl From<SourceError> for MagnetError {
    fn from(error: SourceError) -> Self {
        Self::Source(error)
    }
}

impl From<std::io::Error> for MagnetError {
    fn from(error: std::io::Error) -> Self {
        Self::Source(SourceError::Io(error))
    }
}

impl From<nova_media::MediaError> for MagnetError {
    fn from(error: nova_media::MediaError) -> Self {
        Self::Media(error)
    }
}

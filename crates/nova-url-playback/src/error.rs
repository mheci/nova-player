use std::fmt;

use nova_media::MediaError;
use nova_source::SourceError;

/// Failure from an HTTP/URL playback session.
#[derive(Debug)]
pub enum UrlPlaybackError {
    /// URL validation, redirect policy, timeout, transport or range failure.
    Source(SourceError),
    /// Container probe, demux, decode or seek failure.
    Media(MediaError),
}

impl fmt::Display for UrlPlaybackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(error) => write!(f, "source: {error}"),
            Self::Media(error) => write!(f, "media: {error}"),
        }
    }
}

impl std::error::Error for UrlPlaybackError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source(error) => Some(error),
            Self::Media(error) => Some(error),
        }
    }
}

impl From<SourceError> for UrlPlaybackError {
    fn from(error: SourceError) -> Self {
        Self::Source(error)
    }
}

impl From<MediaError> for UrlPlaybackError {
    fn from(error: MediaError) -> Self {
        Self::Media(error)
    }
}

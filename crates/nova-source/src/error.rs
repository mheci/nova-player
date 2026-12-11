//! Error type shared by all byte sources.

use std::fmt;
use std::io;

/// Failure from a byte source.
///
/// No variant stores a URL, header value, or file name. Error text is safe to
/// log; remote failures are reduced to a status code or a static category.
#[derive(Debug)]
pub enum SourceError {
    /// Local I/O failure. The OS message is kept, but no path is attached.
    Io(io::Error),
    /// Remote status that is not a usable range response.
    HttpStatus(u16),
    /// Transport or protocol failure, reduced to a static category.
    Transport(&'static str),
    /// A configured timeout expired.
    Timeout,
    /// The source was cancelled.
    Cancelled,
    /// More than the configured redirect limit was followed.
    RedirectLimit,
    /// A redirect target failed the scheme/host/userinfo/control policy.
    RedirectRejected(&'static str),
    /// The URL is malformed or has no scheme/host.
    InvalidUrl,
    /// Only `http` and `https` are accepted.
    UnsupportedScheme,
    /// The server answered a ranged request with `200 OK`.
    RangeIgnored,
    /// `Content-Range` did not describe the requested range.
    RangeMismatch,
    /// The server answered `416` for a range that should exist.
    RangeNotSatisfiable,
    /// `Content-Length` disagrees with `Content-Range`.
    HeaderMismatch,
    /// The resource length changed between the probe and a read.
    LengthMismatch { expected: u64, actual: u64 },
    /// The response body ended before the promised range.
    ShortBody { expected: u64, received: u64 },
    /// The caller asked for a buffer larger than the source cap.
    ReadTooLarge { max: usize },
    /// Offset arithmetic would overflow `u64`.
    OffsetOverflow,
    /// A lock was poisoned by a panic in another thread.
    Poisoned,
    /// An append-only file shrank while it was being read.
    FileTruncated,
    /// A final length was supplied that is below the current file length.
    InvalidFinalLength { current: u64, final_len: u64 },
    /// The source was already finalized with a different length.
    AlreadyFinalized { existing: u64, requested: u64 },
    /// The file was truncated or replaced while a read was in flight.
    FileChanged,
    /// An HLS playlist could not be parsed or violated playlist rules.
    InvalidPlaylist(&'static str),
    /// An HLS playlist exceeded the maximum allowed byte size.
    PlaylistTooLarge { max: usize },
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "io error: {e}"),
            Self::HttpStatus(status) => write!(f, "http status {status}"),
            Self::Transport(kind) => write!(f, "http transport error ({kind})"),
            Self::Timeout => f.write_str("timed out"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::RedirectLimit => f.write_str("redirect limit exceeded"),
            Self::RedirectRejected(reason) => write!(f, "redirect rejected ({reason})"),
            Self::InvalidUrl => f.write_str("invalid url"),
            Self::UnsupportedScheme => f.write_str("unsupported url scheme"),
            Self::RangeIgnored => f.write_str("server ignored the range request"),
            Self::RangeMismatch => f.write_str("content-range mismatch"),
            Self::RangeNotSatisfiable => f.write_str("range not satisfiable"),
            Self::HeaderMismatch => f.write_str("content-length/content-range mismatch"),
            Self::LengthMismatch { expected, actual } => {
                write!(
                    f,
                    "resource length changed (expected {expected}, got {actual})"
                )
            }
            Self::ShortBody { expected, received } => {
                write!(f, "short body (expected {expected}, got {received})")
            }
            Self::ReadTooLarge { max } => write!(f, "read exceeds cap of {max} bytes"),
            Self::OffsetOverflow => f.write_str("offset overflow"),
            Self::Poisoned => f.write_str("internal lock poisoned"),
            Self::FileTruncated => f.write_str("file shrank while reading"),
            Self::InvalidFinalLength { current, final_len } => {
                write!(
                    f,
                    "final length {final_len} is below current length {current}"
                )
            }
            Self::AlreadyFinalized {
                existing,
                requested,
            } => {
                write!(f, "already finalized at {existing}, requested {requested}")
            }
            Self::FileChanged => f.write_str("file was truncated or replaced while reading"),
            Self::InvalidPlaylist(reason) => write!(f, "invalid hls playlist ({reason})"),
            Self::PlaylistTooLarge { max } => {
                write!(f, "hls playlist exceeds cap of {max} bytes")
            }
        }
    }
}

impl std::error::Error for SourceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for SourceError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<SourceError> for io::Error {
    fn from(e: SourceError) -> Self {
        match e {
            SourceError::Io(e) => e,
            other => io::Error::other(other),
        }
    }
}

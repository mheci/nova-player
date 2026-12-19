//! Pure-Rust HTTP/URL playback.
//!
//! [`UrlPlayback`] wires a [`nova_source::HttpRangeSource`] into
//! [`nova_media::MediaFile`]: every demuxer read becomes an HTTP range request,
//! and accurate seeks rebuild the container reader over the same range source.
//! No FFmpeg process, codec binary or mpv is involved.
//!
//! ```no_run
//! use nova_url_playback::UrlPlayback;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut playback = UrlPlayback::open("https://example.com/video.mp4")?;
//! let cancel = playback.cancel_handle();
//! let duration = playback.duration_seconds();
//! let seek = playback.seek(30.0)?;
//! if let Some(output) = playback.next_output()? {
//!     println!("duration {duration:?}, seek to {:?}, first output {:?}", seek.actual_seconds, output.pts());
//! }
//! drop(cancel);
//! # Ok(())
//! # }
//! ```
//!
//! Redirects are followed only for `http`/`https`, without downgrade,
//! userinfo, control characters, or public-to-private cross-zone hops, and
//! capped at [`nova_source::HTTP_MAX_REDIRECTS`]. Use [`UrlPlayback::open_public`]
//! when all private/loopback destinations must be rejected.

#![forbid(unsafe_code)]

mod error;
mod playback;

pub use error::UrlPlaybackError;
pub use nova_media::{
    MediaChapter, MediaOutput, SeekOutcome, Track, TrackKind, MAX_VIDEO_DIMENSION, MAX_VIDEO_PIXELS,
};
pub use nova_source::{HttpConfig, SourceError, HTTP_MAX_REDIRECTS, MAX_READ};
pub use playback::{UrlCancelHandle, UrlPlayback, UrlPlaybackStats};

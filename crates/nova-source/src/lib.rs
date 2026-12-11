//! Seekable, bounded-memory byte sources for the Nova demuxer.
//!
//! The crate is deliberately below demuxing: it exposes positioned reads over a
//! local file, an HTTP range resource, or an append-only file being downloaded
//! by rqbit. It never decodes, never calls FFmpeg or mpv, and never buffers a
//! whole resource.
//!
//! ```
//! use nova_source::{ByteSource, FileSource};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let source = FileSource::open("Cargo.toml")?;
//! let mut buf = [0u8; 8];
//! let n = source.read_at(0, &mut buf)?;
//! assert!(n <= buf.len());
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

mod buffered;
mod error;
mod file;
mod growing;
pub mod hls;
mod http;
mod reader;

pub mod redact;

pub use buffered::{
    BufferedByteSource, BufferedCacheStats, BufferedConfig, DEFAULT_BUFFERED_CACHE_BYTES,
    DEFAULT_BUFFERED_CHUNK_SIZE, MAX_BUFFERED_CACHE_BYTES, MIN_BUFFERED_CHUNK_SIZE,
};
pub use error::SourceError;
pub use file::FileSource;
pub use growing::{GrowingConfig, GrowingFileSource};
pub use hls::{
    parse_playlist, select_best_variant, select_best_variant_capped, HlsByteRange, HlsConfig,
    HlsInitSegment, HlsMasterPlaylist, HlsMediaPlaylist, HlsPlaylist, HlsPlaylistType, HlsSegment,
    HlsSegmentFetcher, HlsSegmentSource, HlsVariant, MAX_HLS_PLAYLIST_BYTES, MAX_HLS_SEGMENTS,
    MAX_HLS_VARIANTS,
};
pub use http::{HttpConfig, HttpRangeSource};
pub use reader::SeekableSourceReader;

/// Maximum bytes accepted by one `read_at` call.
pub const MAX_READ: usize = 8 * 1024 * 1024;

/// Hard cap for the growing-file sparse cache.
pub const MAX_GROWING_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// Hard cap for the number of growing-file cache entries.
pub const MAX_GROWING_CACHE_ENTRIES: usize = 1024;

/// Hard cap for HTTP redirects followed by one source.
pub const HTTP_MAX_REDIRECTS: u32 = 5;

/// A positioned, seekable byte source.
///
/// `read_at` returns `Ok(0)` at EOF. A source with an unknown length returns
/// `None` from `len`; callers must not treat that as empty. Implementations are
/// `Send + Sync` so a demuxer can share one source across worker threads.
pub trait ByteSource: Send + Sync {
    /// Total length, or `None` while the final length is unknown.
    fn len(&self) -> Option<u64>;

    /// Whether the source is known to be empty. `None` while length is unknown.
    fn is_empty(&self) -> Option<bool> {
        self.len().map(|length| length == 0)
    }

    /// Copy bytes starting at `offset` into `buf`.
    ///
    /// Returns the number of bytes copied. A short read may occur at EOF, when
    /// `len` is unknown, or when a server returns a shorter 206 range. Callers
    /// must loop; implementations return an error rather than block forever.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, SourceError>;

    /// Whether the source's length is final. Growing sources start as `false`.
    fn is_finalized(&self) -> bool {
        true
    }

    /// Request cancellation of in-flight work. Default is a no-op.
    fn cancel(&self) {}
}

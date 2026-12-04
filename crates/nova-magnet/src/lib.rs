//! Magnet streaming for Nova, built on `nova-source` and rqbit's local API.
//!
//! A session resolves metadata through a [`TorrentBackend`], waits for the
//! caller to choose a file, copies the rqbit stream into a growing local file,
//! and demuxes it with `nova-media` while bytes are still arriving. Playback
//! handles come from `nova-media-playback`; there is no FFmpeg or mpv here.
//!
//! Magnets, trackers and remote URLs are never logged. Backend errors are
//! reduced to static categories, and `MagnetLink`'s `Debug` is redacted.

#![forbid(unsafe_code)]

mod backend;
mod error;
mod magnet;
mod session;
mod source;

pub use backend::{RqbitBackend, TorrentBackend, TorrentFile, TorrentMeta};
pub use error::MagnetError;
pub use magnet::{redact_magnet, redact_tracker, MagnetLink};
pub use session::{MagnetConfig, MagnetPhase, MagnetPlayback, MagnetSession, MagnetStatus};
pub use source::GrowingMediaSource;

//! yt-dlp provider bridge for Nova's pure-Rust URL playback.
//!
//! This crate answers one question: *given a page URL, which direct HTTP(S)
//! URLs, headers and track metadata should the player open?* It invokes the
//! external `yt-dlp` executable with `--dump-single-json`, validates the
//! result, and selects a playable format.
//!
//! It never downloads media, decodes, muxes, or calls FFmpeg/mpv. It also
//! never logs a full URL, query string, cookie or header value: every public
//! URL and header type has a redacting `Debug` implementation.
//!
//! # Hand-off
//!
//! `Track::url()` is a direct `http`/`https` media URL and `Track::headers()`
//! contains the headers that request needs. A progressive format is one video
//! track with audio; separate DASH-style video/audio formats produce two
//! tracks. `nova-url-playback` (or the player's URL source) must open both
//! tracks when there are two.
//!
//! ```no_run
//! use nova_ytdlp::{select_stream, CancelToken, FormatSelection, Ytdlp, YtdlpOptions};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let client = Ytdlp::discover(YtdlpOptions::default())?;
//! let cancel = CancelToken::new();
//! let info = client.probe("https://example.com/video", &cancel)?;
//! let stream = select_stream(&info, FormatSelection::MaxHeight(1080))?;
//! for track in &stream.tracks {
//!     // Do not log `track.url().as_str()`.
//!     println!("{:?} {} {}", track.kind, track.format_id, track.headers().len());
//! }
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

mod config;
mod error;
mod headers;
mod json;
mod process;
pub mod redact;
mod select;
mod urls;

pub use config::{find_ytdlp, CookieSource, YtdlpOptions, DEFAULT_TIMEOUT, MAX_TIMEOUT};
pub use error::YtdlpError;
pub use headers::{
    Headers, MAX_HEADERS, MAX_HEADER_BYTES, MAX_HEADER_NAME_LEN, MAX_HEADER_VALUE_LEN,
};
pub use json::{parse_metadata, sanitize_text, Format, VideoInfo};
pub use process::{CancelToken, Ytdlp, METADATA_OUTPUT_LIMIT};
pub use select::{select_stream, FormatSelection, ResolvedStream, Track, TrackKind};
pub use urls::{normalize_input_url, ProxyUrl, StreamUrl, MAX_PROXY_URL_LEN, MAX_URL_LEN};

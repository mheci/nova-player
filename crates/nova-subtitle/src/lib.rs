#![forbid(unsafe_code)]
//! Pure-Rust subtitle parsing and rasterization spike for Nova Player.
//!
//! * SRT: cue times, multi-line text, optional indexes, overlap lookup.
//! * ASS/SSA: script info, style table, dialogue events, common inline tags.
//! * Layout: cosmic-text with system fonts discovered by fontdb.
//! * Raster: swash glyph masks composited into an RGBA bitmap, or packed into
//!   a GPU-ready RGBA atlas with per-glyph UVs and tint colours.
//! * PNG: the pure-Rust `png` crate.
//!
//! ```no_run
//! use nova_subtitle::{parse_auto, RenderOptions, Renderer};
//!
//! let track = parse_auto(include_str!("../fixtures/basic.srt")).unwrap();
//! let mut renderer = Renderer::new();
//! let bitmap = renderer
//!     .render_track_at(&track, 1.5, 1920, 1080, &RenderOptions::default())
//!     .unwrap();
//! bitmap.write_png("frame.png").unwrap();
//! ```

mod ass;
mod atlas;
mod bitmap;
mod model;
mod render;
mod srt;
mod tags;

pub use ass::parse_ass;
pub use atlas::{
    AtlasDecoration, AtlasFrame, AtlasGlyph, AtlasKey, GlyphAtlas, GlyphRect, DEFAULT_ATLAS_SIZE,
};
pub use bitmap::Bitmap;
pub use model::{
    Alignment, Event, HorizontalAlignment, ParseError, Rgba, Style, SubtitleFormat, Track,
    VerticalAlignment,
};
pub use render::{RenderOptions, Renderer};
pub use srt::parse_srt;
pub use tags::{parse_ass_text, StyledText, TextSpan};

/// Pick ASS for documents with ASS headers/dialogue lines, SRT otherwise.
pub fn parse_auto(input: &str) -> Result<Track, ParseError> {
    let looks_like_ass = input.lines().any(|line| {
        let line = line.trim_start().to_ascii_lowercase();
        line.starts_with("[script info]")
            || line.starts_with("dialogue:")
            || line.starts_with("[v4+ styles]")
            || line.starts_with("[v4 styles]")
            || line.starts_with("[events]")
    });
    if looks_like_ass {
        parse_ass(input)
    } else {
        parse_srt(input)
    }
}

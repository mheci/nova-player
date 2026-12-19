#![forbid(unsafe_code)]
//! Pure-Rust subtitle parsing, PGS bitmap decoding, rasterization and GPU-ready
//! compositing engine for Nova Player.
//!
//! * SRT & WebVTT: cue times, multi-line text, settings, inline formatting, overlap lookup.
//! * ASS/SSA: script info, style table, dialogue events, full override tags (`\an`, `\pos`,
//!   `\move`, `\fn`, `\fs`, `\b`/`\i`/`\u`/`\s`, `\1c`–`\4c`, `\alpha`/`\1a`–`\4a`,
//!   `\bord`/`\shad`/`\blur`/`\be`, `\fad`/`\fade`, `\t(...)`, `\k`/`\kf`/`\ko`,
//!   `\clip`/`\iclip`, `\p` vector drawings).
//! * Blu-ray PGS (`.sup`): pure-Rust `PCS`/`WDS`/`PDS`/`ODS`/`END` RLE bitmap decoder.
//! * Layout & Raster: `cosmic-text` + `swash` with true morphological stroked outlines,
//!   soft blurred drop shadows, and HDR-aware SDR-white-level luminance scaling.
//! * Unified Compositor: dual-subtitle rendering (primary bottom + secondary top),
//!   timing delay, scale, external subtitle auto-discovery, and shelf-packed GPU-ready
//!   [`SubtitleAtlasFrame`] output with monotonic `generation: u64` cache keys.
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
mod compositor;
mod discovery;
#[cfg(test)]
#[path = "../../../tools/fuzz_harness.rs"]
pub(crate) mod fuzz_harness;
mod model;
mod pgs;
mod render;
mod srt;
mod tags;
mod vtt;

pub use ass::parse_ass;
pub use atlas::{
    AtlasCommand, AtlasDecoration, AtlasFrame, AtlasGlyph, AtlasKey, GlyphAtlas, GlyphRect,
    DEFAULT_ATLAS_SIZE, MAX_ATLAS_SIZE,
};
pub use bitmap::Bitmap;
pub use compositor::{
    SubtitleAtlasFrame, SubtitleCompositor, SubtitleDocument, SubtitleOverlayRect, SubtitleSlot,
};
pub use discovery::{
    discover_external_subtitles, format_from_extension, normalize_language_tag, DiscoveredSubtitle,
};
pub use model::{
    linear_to_srgb, scale_rgba_buffer_for_hdr, scale_rgba_for_hdr, srgb_to_linear, Alignment,
    DocumentFormat, Event, HorizontalAlignment, ParseError, Rgba, Style, SubtitleFormat,
    SubtitleRenderOptions, Track, VerticalAlignment,
};
pub use pgs::{
    decode_pgs_rle, parse_pgs, ycrcb_to_rgba, BitmapSubtitleCue, BitmapSubtitleRect, PgsDecoder,
    PgsSegmentType, PgsTrack, PGS_SUP_MAGIC, PGS_TIMEBASE,
};
pub use render::{RenderOptions, RenderedOverlay, Renderer};
pub use srt::parse_srt;
pub use tags::{
    parse_ass_text, parse_vector_drawing, ClipRect, EvaluatedSpanStyle, FadeEffect, KaraokeMode,
    KaraokeTiming, MoveEffect, StyledText, TextSpan, Transform, TransformTarget, VectorCommand,
    VectorDrawing,
};
pub use vtt::parse_vtt;

/// Pick ASS for documents with ASS headers/dialogue lines, WebVTT for `WEBVTT`
/// documents, and SRT otherwise.
pub fn parse_auto(input: &str) -> Result<Track, ParseError> {
    let stripped = input.strip_prefix('\u{feff}').unwrap_or(input);
    let first_non_empty = stripped
        .lines()
        .map(str::trim_start)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    if first_non_empty.starts_with("WEBVTT") {
        return parse_vtt(input);
    }

    let looks_like_ass = stripped.lines().any(|line| {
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

//! Unified subtitle document and GPU-ready subtitle compositor.
//!
//! Combines SRT, WebVTT, ASS/SSA, and Blu-ray PGS (`.sup`) under one
//! [`SubtitleDocument`] type and renders primary (bottom) + optional secondary
//! (top) tracks into a packed RGBA8 [`SubtitleAtlasFrame`] with a monotonic
//! `generation: u64` cache key ready for direct GPU texture upload.

use std::path::Path;

use crate::bitmap::Bitmap;
use crate::discovery::format_from_extension;
use crate::model::{
    scale_rgba_buffer_for_hdr, DocumentFormat, ParseError, Rgba, SubtitleFormat,
    SubtitleRenderOptions, Track,
};
use crate::pgs::{parse_pgs, PgsTrack, PGS_SUP_MAGIC};
use crate::render::Renderer;
use crate::tags::parse_ass_text;

/// Gutter in pixels separating packed rects inside [`SubtitleAtlasFrame`].
const ATLAS_GUTTER: u32 = 1;

/// Maximum atlas row width before wrapping to a new shelf.
const ATLAS_MAX_ROW_WIDTH: u32 = 2048;

/// Which subtitle slot an overlay belongs to in dual-subtitle playback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SubtitleSlot {
    Primary,
    Secondary,
}

/// Unified subtitle document covering text (SRT, WebVTT, ASS/SSA) and bitmap (PGS) tracks.
#[derive(Clone, Debug)]
pub enum SubtitleDocument {
    Text(Track),
    Pgs(PgsTrack),
}

impl SubtitleDocument {
    /// Parse a text subtitle document (ASS/SSA, WebVTT, or SRT) automatically.
    pub fn from_str_auto(input: &str) -> Result<Self, ParseError> {
        Ok(Self::Text(crate::parse_auto(input)?))
    }

    /// Parse raw bytes into a [`SubtitleDocument`], automatically handling binary
    /// Blu-ray PGS (`.sup`) streams and UTF-8 text formats (ASS/SSA, WebVTT, SRT).
    pub fn from_bytes(bytes: &[u8], extension_hint: Option<&str>) -> Result<Self, ParseError> {
        let hint_is_pgs = extension_hint
            .and_then(format_from_extension)
            .is_some_and(|fmt| fmt == DocumentFormat::Pgs);
        if hint_is_pgs || bytes.starts_with(&PGS_SUP_MAGIC) {
            return Ok(Self::Pgs(parse_pgs(bytes)?));
        }

        let text = std::str::from_utf8(bytes)
            .map_err(|_| ParseError::new(1, "subtitle file is not valid UTF-8 or PGS"))?;

        match extension_hint.and_then(format_from_extension) {
            Some(DocumentFormat::Ass) => Ok(Self::Text(crate::parse_ass(text)?)),
            Some(DocumentFormat::WebVtt) => Ok(Self::Text(crate::parse_vtt(text)?)),
            Some(DocumentFormat::Srt) => Ok(Self::Text(crate::parse_srt(text)?)),
            _ => Self::from_str_auto(text),
        }
    }

    /// Load and parse a subtitle file from disk (`.ass`, `.ssa`, `.srt`, `.vtt`, `.sup`).
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, Box<dyn std::error::Error>> {
        let path = path.as_ref();
        let bytes = std::fs::read(path)?;
        let ext = path.extension().and_then(|e| e.to_str());
        Ok(Self::from_bytes(&bytes, ext)?)
    }

    pub fn format(&self) -> DocumentFormat {
        match self {
            Self::Text(track) => track.format().into(),
            Self::Pgs(_) => DocumentFormat::Pgs,
        }
    }

    pub fn is_bitmap(&self) -> bool {
        matches!(self, Self::Pgs(_))
    }

    pub fn cue_count(&self) -> usize {
        match self {
            Self::Text(track) => track.events().len(),
            Self::Pgs(pgs) => pgs.cues().len(),
        }
    }

    fn active_signature(&self, seconds: f64) -> (Vec<usize>, bool) {
        match self {
            Self::Text(track) => {
                let indices = track.active_indices_at(seconds);
                let animated = track.format() != SubtitleFormat::Srt
                    && indices.iter().any(|&idx| {
                        let ev = &track.events()[idx];
                        let style = track.style_for(ev);
                        parse_ass_text(&ev.text, style, track.styles()).has_time_animation()
                    });
                (indices, animated)
            }
            Self::Pgs(pgs) => (pgs.active_indices_at(seconds), false),
        }
    }
}

/// One positioned quad inside a [`SubtitleAtlasFrame`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SubtitleOverlayRect {
    pub slot: SubtitleSlot,
    /// Destination rectangle in screen/canvas pixels.
    pub dst_x: i32,
    pub dst_y: i32,
    pub dst_width: u32,
    pub dst_height: u32,
    /// Source rectangle in packed atlas texture pixels.
    pub src_x: u32,
    pub src_y: u32,
    pub src_width: u32,
    pub src_height: u32,
    /// Normalized `[u0, v0, u1, v1]` texture coordinates in `[0.0, 1.0]`.
    pub uv: [f32; 4],
}

/// GPU-ready packed RGBA8 subtitle overlay frame with `generation` cache key.
///
/// Upload `rgba` (`atlas_width x atlas_height`, straight-alpha RGBA8) to a GPU
/// texture only when `generation` changes, then draw one textured quad per entry
/// in `rects` at `(dst_x, dst_y, dst_width, dst_height)` using `uv`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SubtitleAtlasFrame {
    pub generation: u64,
    pub canvas_width: u32,
    pub canvas_height: u32,
    pub atlas_width: u32,
    pub atlas_height: u32,
    pub rgba: Vec<u8>,
    pub rects: Vec<SubtitleOverlayRect>,
}

impl SubtitleAtlasFrame {
    pub fn is_empty(&self) -> bool {
        self.rects.is_empty() || self.atlas_width == 0 || self.atlas_height == 0
    }

    /// Composite this packed atlas frame onto a full-canvas RGBA8 [`Bitmap`].
    pub fn to_bitmap(&self, background: Option<Rgba>) -> Option<Bitmap> {
        let mut out = Bitmap::new(
            self.canvas_width,
            self.canvas_height,
            background.unwrap_or(Rgba::TRANSPARENT),
        )?;
        if self.is_empty() {
            return Some(out);
        }
        let atlas_w = self.atlas_width as usize;
        for rect in &self.rects {
            if rect.dst_width == 0
                || rect.dst_height == 0
                || rect.src_width == 0
                || rect.src_height == 0
            {
                continue;
            }
            if rect.dst_width == rect.src_width && rect.dst_height == rect.src_height {
                for row in 0..rect.src_height {
                    let py = rect.dst_y + row as i32;
                    if py < 0 || py >= out.height as i32 {
                        continue;
                    }
                    let src_row = (rect.src_y + row) as usize * atlas_w;
                    for col in 0..rect.src_width {
                        let px = rect.dst_x + col as i32;
                        if px < 0 || px >= out.width as i32 {
                            continue;
                        }
                        let off = (src_row + (rect.src_x + col) as usize) * 4;
                        let a = self.rgba[off + 3];
                        if a > 0 {
                            out.blend(
                                px,
                                py,
                                Rgba::with_alpha(
                                    self.rgba[off],
                                    self.rgba[off + 1],
                                    self.rgba[off + 2],
                                    a,
                                ),
                            );
                        }
                    }
                }
            } else {
                // Bilinear-sampled scaling for resized PGS bitmaps.
                let sx_ratio = rect.src_width as f32 / rect.dst_width as f32;
                let sy_ratio = rect.src_height as f32 / rect.dst_height as f32;
                for dy in 0..rect.dst_height {
                    let py = rect.dst_y + dy as i32;
                    if py < 0 || py >= out.height as i32 {
                        continue;
                    }
                    let sy = ((dy as f32 + 0.5) * sy_ratio - 0.5)
                        .clamp(0.0, (rect.src_height - 1) as f32);
                    let y0 = sy.floor() as u32;
                    let y1 = (y0 + 1).min(rect.src_height - 1);
                    let fy = sy - y0 as f32;

                    for dx in 0..rect.dst_width {
                        let px = rect.dst_x + dx as i32;
                        if px < 0 || px >= out.width as i32 {
                            continue;
                        }
                        let sx = ((dx as f32 + 0.5) * sx_ratio - 0.5)
                            .clamp(0.0, (rect.src_width - 1) as f32);
                        let x0 = sx.floor() as u32;
                        let x1 = (x0 + 1).min(rect.src_width - 1);
                        let fx = sx - x0 as f32;

                        let sample = |cx: u32, cy: u32| -> [f32; 4] {
                            let off = ((rect.src_y + cy) as usize * atlas_w
                                + (rect.src_x + cx) as usize)
                                * 4;
                            [
                                self.rgba[off] as f32,
                                self.rgba[off + 1] as f32,
                                self.rgba[off + 2] as f32,
                                self.rgba[off + 3] as f32,
                            ]
                        };
                        let c00 = sample(x0, y0);
                        let c10 = sample(x1, y0);
                        let c01 = sample(x0, y1);
                        let c11 = sample(x1, y1);
                        let w00 = (1.0 - fx) * (1.0 - fy);
                        let w10 = fx * (1.0 - fy);
                        let w01 = (1.0 - fx) * fy;
                        let w11 = fx * fy;

                        let a = (c00[3] * w00 + c10[3] * w10 + c01[3] * w01 + c11[3] * w11)
                            .round()
                            .clamp(0.0, 255.0) as u8;
                        if a == 0 {
                            continue;
                        }
                        let premul = |ch: usize| -> f32 {
                            c00[ch] * c00[3] * w00
                                + c10[ch] * c10[3] * w10
                                + c01[ch] * c01[3] * w01
                                + c11[ch] * c11[3] * w11
                        };
                        let alpha_sum = c00[3] * w00 + c10[3] * w10 + c01[3] * w01 + c11[3] * w11;
                        if alpha_sum <= 0.001 {
                            continue;
                        }
                        let r = (premul(0) / alpha_sum).round().clamp(0.0, 255.0) as u8;
                        let g = (premul(1) / alpha_sum).round().clamp(0.0, 255.0) as u8;
                        let b = (premul(2) / alpha_sum).round().clamp(0.0, 255.0) as u8;
                        out.blend(px, py, Rgba::with_alpha(r, g, b, a));
                    }
                }
            }
        }
        Some(out)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FrameCacheKey {
    doc_revision: u64,
    width: u32,
    height: u32,
    sdr_white_bits: u32,
    hdr_peak_bits: u32,
    scale_bits: u32,
    delay_ms: i64,
    secondary_delay_ms: Option<i64>,
    primary_active: Vec<usize>,
    secondary_active: Vec<usize>,
}

struct PendingOverlay {
    slot: SubtitleSlot,
    dst_x: i32,
    dst_y: i32,
    dst_width: u32,
    dst_height: u32,
    src_width: u32,
    src_height: u32,
    rgba: Vec<u8>,
}

/// Unified subtitle compositor supporting dual subtitles, timing offset, scaling,
/// HDR luminance attenuation, and cached GPU-ready [`SubtitleAtlasFrame`] generation.
pub struct SubtitleCompositor {
    renderer: Renderer,
    primary: Option<SubtitleDocument>,
    secondary: Option<SubtitleDocument>,
    options: SubtitleRenderOptions,
    secondary_delay_ms: Option<i64>,
    doc_revision: u64,
    generation: u64,
    cache_key: Option<FrameCacheKey>,
    cached_frame: SubtitleAtlasFrame,
}

impl Default for SubtitleCompositor {
    fn default() -> Self {
        Self::new()
    }
}

impl SubtitleCompositor {
    pub fn new() -> Self {
        Self {
            renderer: Renderer::new(),
            primary: None,
            secondary: None,
            options: SubtitleRenderOptions::default(),
            secondary_delay_ms: None,
            doc_revision: 0,
            generation: 0,
            cache_key: None,
            cached_frame: SubtitleAtlasFrame::default(),
        }
    }

    pub fn set_primary(&mut self, doc: Option<SubtitleDocument>) {
        self.primary = doc;
        self.doc_revision = self.doc_revision.wrapping_add(1);
        self.cache_key = None;
    }

    pub fn set_secondary(&mut self, doc: Option<SubtitleDocument>) {
        self.secondary = doc;
        self.doc_revision = self.doc_revision.wrapping_add(1);
        self.cache_key = None;
    }

    pub fn primary(&self) -> Option<&SubtitleDocument> {
        self.primary.as_ref()
    }

    pub fn secondary(&self) -> Option<&SubtitleDocument> {
        self.secondary.as_ref()
    }

    pub fn options(&self) -> &SubtitleRenderOptions {
        &self.options
    }

    pub fn set_options(&mut self, options: SubtitleRenderOptions) {
        self.options = options;
        self.cache_key = None;
    }

    pub fn set_delay_ms(&mut self, delay_ms: i64) {
        self.options.delay_ms = delay_ms;
        self.cache_key = None;
    }

    pub fn set_secondary_delay_ms(&mut self, delay_ms: Option<i64>) {
        self.secondary_delay_ms = delay_ms;
        self.cache_key = None;
    }

    pub fn set_scale(&mut self, scale: f32) {
        self.options.scale = scale;
        self.cache_key = None;
    }

    pub fn set_hdr_luminance(&mut self, sdr_white_nits: f32, hdr_peak_nits: f32) {
        self.options.sdr_white_nits = sdr_white_nits;
        self.options.hdr_peak_nits = hdr_peak_nits;
        self.cache_key = None;
    }

    /// Current monotonic atlas generation counter.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Compose primary (bottom) and secondary (top) subtitles at `seconds` into a
    /// GPU-ready packed [`SubtitleAtlasFrame`].
    ///
    /// When the active cues have not changed and none contain time-varying ASS
    /// animations (`\move`, `\fad`, `\t`, karaoke), the previously packed frame
    /// is returned directly with an unchanged `generation`.
    pub fn compose_at(
        &mut self,
        seconds: f64,
        width: u32,
        height: u32,
    ) -> Option<&SubtitleAtlasFrame> {
        if width == 0 || height == 0 {
            return None;
        }
        // Guard against overflowing canvas dimensions.
        let _ = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;

        let primary_time = self.options.track_time(seconds);
        let secondary_opts = SubtitleRenderOptions {
            delay_ms: self.secondary_delay_ms.unwrap_or(self.options.delay_ms),
            ..self.options
        };
        let secondary_time = secondary_opts.track_time(seconds);

        let (primary_active, primary_anim) = self
            .primary
            .as_ref()
            .map(|doc| doc.active_signature(primary_time))
            .unwrap_or_default();
        let (secondary_active, secondary_anim) = self
            .secondary
            .as_ref()
            .map(|doc| doc.active_signature(secondary_time))
            .unwrap_or_default();

        let key = FrameCacheKey {
            doc_revision: self.doc_revision,
            width,
            height,
            sdr_white_bits: self.options.sdr_white_nits.to_bits(),
            hdr_peak_bits: self.options.hdr_peak_nits.to_bits(),
            scale_bits: self.options.effective_scale().to_bits(),
            delay_ms: self.options.delay_ms,
            secondary_delay_ms: self.secondary_delay_ms,
            primary_active: primary_active.clone(),
            secondary_active: secondary_active.clone(),
        };

        if !primary_anim && !secondary_anim && self.cache_key.as_ref() == Some(&key) {
            return Some(&self.cached_frame);
        }

        let mut overlays: Vec<PendingOverlay> = Vec::new();

        if let Some(ref primary) = self.primary {
            collect_slot_overlays(
                &mut self.renderer,
                primary,
                &primary_active,
                primary_time,
                width,
                height,
                &self.options,
                SubtitleSlot::Primary,
                &mut overlays,
            );
        }

        if let Some(ref secondary) = self.secondary {
            collect_slot_overlays(
                &mut self.renderer,
                secondary,
                &secondary_active,
                secondary_time,
                width,
                height,
                &secondary_opts,
                SubtitleSlot::Secondary,
                &mut overlays,
            );
        }

        self.generation = self.generation.wrapping_add(1).max(1);
        self.cached_frame = pack_overlays(self.generation, width, height, overlays)?;
        self.cache_key = if primary_anim || secondary_anim {
            None
        } else {
            Some(key)
        };
        Some(&self.cached_frame)
    }

    /// Convenience helper to composite the active subtitles directly into a full-canvas [`Bitmap`].
    pub fn render_bitmap_at(&mut self, seconds: f64, width: u32, height: u32) -> Option<Bitmap> {
        let background = self.options.background;
        let frame = self.compose_at(seconds, width, height)?;
        frame.to_bitmap(background)
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_slot_overlays(
    renderer: &mut Renderer,
    doc: &SubtitleDocument,
    active_indices: &[usize],
    track_time: f64,
    canvas_width: u32,
    canvas_height: u32,
    options: &SubtitleRenderOptions,
    slot: SubtitleSlot,
    out: &mut Vec<PendingOverlay>,
) {
    let force_top = slot == SubtitleSlot::Secondary;
    match doc {
        SubtitleDocument::Text(track) => {
            for &idx in active_indices {
                let Some(event) = track.events().get(idx) else {
                    continue;
                };
                if let Some(ov) = renderer.render_event_overlay(
                    track,
                    event,
                    track_time,
                    canvas_width,
                    canvas_height,
                    options,
                    force_top,
                ) {
                    out.push(PendingOverlay {
                        slot,
                        dst_x: ov.x,
                        dst_y: ov.y,
                        dst_width: ov.width,
                        dst_height: ov.height,
                        src_width: ov.width,
                        src_height: ov.height,
                        rgba: ov.rgba,
                    });
                }
            }
        }
        SubtitleDocument::Pgs(pgs) => {
            let user_scale = options.effective_scale();
            for &idx in active_indices {
                let Some(cue) = pgs.cues().get(idx) else {
                    continue;
                };
                let sx = canvas_width as f32 / cue.video_width.max(1) as f32;
                let sy = canvas_height as f32 / cue.video_height.max(1) as f32;
                for rect in &cue.rects {
                    if rect.width == 0 || rect.height == 0 {
                        continue;
                    }
                    let base_w = rect.width as f32 * sx;
                    let base_h = rect.height as f32 * sy;
                    let scaled_w = (base_w * user_scale).round().max(1.0) as u32;
                    let scaled_h = (base_h * user_scale).round().max(1.0) as u32;

                    // Keep center X when scaling PGS bitmaps.
                    let center_x = rect.x as f32 * sx + base_w * 0.5;
                    let dst_x = (center_x - scaled_w as f32 * 0.5).round() as i32;

                    let mut dst_y = (rect.y as f32 * sy).round() as i32;
                    if force_top && dst_y + (scaled_h as i32 / 2) > (canvas_height as i32 / 2) {
                        // Mirror bottom-positioned secondary PGS bitmap cleanly into the top margin.
                        let bottom_margin =
                            (canvas_height as i32 - (dst_y + scaled_h as i32)).max(24);
                        dst_y = bottom_margin.min((canvas_height as i32 - scaled_h as i32).max(0));
                    }

                    let mut rgba = rect.rgba.clone();
                    scale_rgba_buffer_for_hdr(&mut rgba, options);

                    out.push(PendingOverlay {
                        slot,
                        dst_x,
                        dst_y,
                        dst_width: scaled_w,
                        dst_height: scaled_h,
                        src_width: rect.width,
                        src_height: rect.height,
                        rgba,
                    });
                }
            }
        }
    }
}

/// Shelf-pack rendered overlay bitmaps into a single RGBA8 GPU atlas texture.
fn pack_overlays(
    generation: u64,
    canvas_width: u32,
    canvas_height: u32,
    overlays: Vec<PendingOverlay>,
) -> Option<SubtitleAtlasFrame> {
    if overlays.is_empty() {
        return Some(SubtitleAtlasFrame {
            generation,
            canvas_width,
            canvas_height,
            atlas_width: 0,
            atlas_height: 0,
            rgba: Vec::new(),
            rects: Vec::new(),
        });
    }

    let max_item_w = overlays.iter().map(|o| o.src_width).max().unwrap_or(0);
    let max_row_w = ATLAS_MAX_ROW_WIDTH.max(max_item_w + ATLAS_GUTTER * 2);

    let mut placements: Vec<(u32, u32)> = Vec::with_capacity(overlays.len());
    let mut cursor_x = ATLAS_GUTTER;
    let mut cursor_y = ATLAS_GUTTER;
    let mut shelf_h = 0u32;
    let mut atlas_w = 0u32;

    for ov in &overlays {
        if cursor_x + ov.src_width + ATLAS_GUTTER > max_row_w && cursor_x > ATLAS_GUTTER {
            cursor_x = ATLAS_GUTTER;
            cursor_y = cursor_y.checked_add(shelf_h)?.checked_add(ATLAS_GUTTER)?;
            shelf_h = 0;
        }
        placements.push((cursor_x, cursor_y));
        cursor_x = cursor_x
            .checked_add(ov.src_width)?
            .checked_add(ATLAS_GUTTER)?;
        atlas_w = atlas_w.max(cursor_x);
        shelf_h = shelf_h.max(ov.src_height);
    }

    let atlas_h = cursor_y.checked_add(shelf_h)?.checked_add(ATLAS_GUTTER)?;
    let pixel_count = (atlas_w as usize).checked_mul(atlas_h as usize)?;
    let byte_len = pixel_count.checked_mul(4)?;
    let mut rgba = Vec::new();
    rgba.try_reserve_exact(byte_len).ok()?;
    rgba.resize(byte_len, 0);

    let mut rects = Vec::with_capacity(overlays.len());
    let inv_w = 1.0 / atlas_w as f32;
    let inv_h = 1.0 / atlas_h as f32;

    for (ov, (px, py)) in overlays.into_iter().zip(placements) {
        let row_bytes = (ov.src_width as usize) * 4;
        for row in 0..ov.src_height {
            let src_off = (row as usize) * row_bytes;
            let dst_off = (((py + row) as usize) * (atlas_w as usize) + (px as usize)) * 4;
            rgba[dst_off..dst_off + row_bytes]
                .copy_from_slice(&ov.rgba[src_off..src_off + row_bytes]);
        }
        rects.push(SubtitleOverlayRect {
            slot: ov.slot,
            dst_x: ov.dst_x,
            dst_y: ov.dst_y,
            dst_width: ov.dst_width,
            dst_height: ov.dst_height,
            src_x: px,
            src_y: py,
            src_width: ov.src_width,
            src_height: ov.src_height,
            uv: [
                px as f32 * inv_w,
                py as f32 * inv_h,
                (px + ov.src_width) as f32 * inv_w,
                (py + ov.src_height) as f32 * inv_h,
            ],
        });
    }

    Some(SubtitleAtlasFrame {
        generation,
        canvas_width,
        canvas_height,
        atlas_width: atlas_w,
        atlas_height: atlas_h,
        rgba,
        rects,
    })
}

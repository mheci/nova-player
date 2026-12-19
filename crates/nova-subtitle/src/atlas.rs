//! GPU-ready RGBA glyph atlas.
//!
//! Masks are packed into one straight-alpha RGBA8 texture (white RGB, coverage
//! in alpha) so a GPU can tint each glyph with the body/outline/shadow colours
//! carried by [`AtlasFrame`]. One-pixel gutters keep bilinear sampling from
//! bleeding between cells.
//!
//! Outlines are stored as an **exterior-ring** mask (`dilated - body`) so
//! translucent primary fills never show outline colour bleeding through glyph
//! interiors, while a separate full dilated silhouette mask is packed for drop
//! shadows when `outline > 0`.

use crate::model::Rgba;
use cosmic_text::{CacheKey, SwashContent, SwashImage};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

/// Default atlas edge length in pixels.
pub const DEFAULT_ATLAS_SIZE: u32 = 1024;

/// Maximum atlas edge length in pixels when growing on demand.
pub const MAX_ATLAS_SIZE: u32 = 4096;

/// Cache key for a baked glyph: a hash of the swash key plus the outline
/// radius in pixels.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct AtlasKey {
    pub glyph: u64,
    pub outline: u16,
}

impl AtlasKey {
    pub fn new(glyph: CacheKey, outline: u16) -> Self {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        glyph.hash(&mut hasher);
        Self {
            glyph: hasher.finish(),
            outline,
        }
    }
}

/// Packed mask rectangle and its offset from the glyph origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlyphRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub offset_x: i32,
    pub offset_y: i32,
}

impl GlyphRect {
    /// Normalised `(u0, v0, u1, v1)` rectangle for the atlas texture.
    pub fn uv(&self, atlas_size: u32) -> (f32, f32, f32, f32) {
        if atlas_size == 0 {
            return (0.0, 0.0, 0.0, 0.0);
        }
        let size = atlas_size as f32;
        (
            (self.x as f32 / size).clamp(0.0, 1.0),
            (self.y as f32 / size).clamp(0.0, 1.0),
            ((self.x + self.width) as f32 / size).clamp(0.0, 1.0),
            ((self.y + self.height) as f32 / size).clamp(0.0, 1.0),
        )
    }

    /// Clip a 1:1 pixel quad placed at `(origin_x + self.offset_x, origin_y + self.offset_y)`
    /// against `[0, canvas_w) x [0, canvas_h)`. Returns `None` if completely off-canvas.
    pub(crate) fn clip_to_canvas(
        self,
        origin_x: i32,
        origin_y: i32,
        canvas_w: u32,
        canvas_h: u32,
    ) -> Option<Self> {
        if self.width == 0 || self.height == 0 || canvas_w == 0 || canvas_h == 0 {
            return None;
        }
        let qx0 = origin_x as i64 + self.offset_x as i64;
        let qy0 = origin_y as i64 + self.offset_y as i64;
        let qx1 = qx0 + self.width as i64;
        let qy1 = qy0 + self.height as i64;

        let cx0 = qx0.max(0);
        let cy0 = qy0.max(0);
        let cx1 = qx1.min(canvas_w as i64);
        let cy1 = qy1.min(canvas_h as i64);

        if cx0 >= cx1 || cy0 >= cy1 {
            return None;
        }

        let trim_left = (cx0 - qx0) as u32;
        let trim_top = (cy0 - qy0) as u32;
        let new_w = (cx1 - cx0) as u32;
        let new_h = (cy1 - cy0) as u32;

        Some(Self {
            x: self.x + trim_left,
            y: self.y + trim_top,
            width: new_w,
            height: new_h,
            offset_x: self.offset_x + trim_left as i32,
            offset_y: self.offset_y + trim_top as i32,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PackedGlyph {
    pub body: GlyphRect,
    /// Exterior-ring outline mask (`dilated - body`).
    pub outline: Option<GlyphRect>,
    /// Full dilated silhouette mask used for drop shadows when `outline.is_some()`.
    pub silhouette: Option<GlyphRect>,
}

/// One glyph draw command: layered quads share the packed masks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AtlasGlyph {
    pub body: GlyphRect,
    /// Exterior-ring outline mask (does not bleed through translucent primary fill).
    pub outline: Option<GlyphRect>,
    /// Full silhouette mask for drop shadow (placed at `(x + shadow_dx, y + shadow_dy)`).
    pub shadow: Option<GlyphRect>,
    /// Glyph origin in canvas pixels; add a rect's `offset_*` to place a quad.
    pub x: i32,
    pub y: i32,
    /// Shadow displacement from the glyph origin `(x, y)`.
    pub shadow_dx: i32,
    pub shadow_dy: i32,
    pub colour: Rgba,
    pub outline_colour: Rgba,
    pub shadow_colour: Rgba,
}

/// A solid decoration rectangle (underline/strikeout), clipped to the canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtlasDecoration {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub colour: Rgba,
}

impl AtlasDecoration {
    pub(crate) fn clip_to_canvas(self, canvas_w: u32, canvas_h: u32) -> Option<Self> {
        if self.width == 0 || self.height == 0 || canvas_w == 0 || canvas_h == 0 {
            return None;
        }
        let x0 = (self.x as i64).max(0);
        let y0 = (self.y as i64).max(0);
        let x1 = (self.x as i64 + self.width as i64).min(canvas_w as i64);
        let y1 = (self.y as i64 + self.height as i64).min(canvas_h as i64);
        if x0 >= x1 || y0 >= y1 {
            return None;
        }
        Some(Self {
            x: x0 as i32,
            y: y0 as i32,
            width: (x1 - x0) as u32,
            height: (y1 - y0) as u32,
            colour: self.colour,
        })
    }
}

/// Unified draw command preserving cross-type and cross-layer compositing order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AtlasCommand {
    Glyph(AtlasGlyph),
    Decoration(AtlasDecoration),
}

/// Everything a GPU needs for laid-out cue(s), in canvas pixels.
///
/// Iterate [`Self::commands`] to preserve exact cross-layer draw order when
/// overlapping cues mix glyphs and decorations.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AtlasFrame {
    pub commands: Vec<AtlasCommand>,
    pub glyphs: Vec<AtlasGlyph>,
    pub decorations: Vec<AtlasDecoration>,
}

/// Coverage masks for a glyph, its exterior-ring outline, and its dilated silhouette.
pub(crate) struct GlyphMasks {
    pub width: u32,
    pub height: u32,
    pub body: Vec<u8>,
    pub outline_width: u32,
    pub outline_height: u32,
    /// Exterior-ring mask (`silhouette - body`) so translucent fills stay untinted.
    pub outline: Vec<u8>,
    /// Full dilated silhouette (`max` disc filter) for drop shadows.
    pub silhouette: Vec<u8>,
    pub body_offset_x: i32,
    pub body_offset_y: i32,
    pub outline_offset_x: i32,
    pub outline_offset_y: i32,
}

impl GlyphMasks {
    pub(crate) fn has_outline(&self) -> bool {
        !self.outline.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InsertError {
    /// Empty or unsupported (`SubpixelMask`) glyph image; safe to skip.
    UnsupportedContent,
    /// Current atlas has insufficient free space; caller should clear/grow and rebuild frame.
    AtlasFull,
    /// Glyph exceeds even [`MAX_ATLAS_SIZE`]; frame cannot be packed completely.
    GlyphTooLarge,
}

fn coverage(image: &SwashImage) -> Option<(u32, u32, Vec<u8>)> {
    let width = image.placement.width;
    let height = image.placement.height;
    if width == 0 || height == 0 {
        return None;
    }
    let stride = match image.content {
        SwashContent::Mask => 1,
        SwashContent::Color => 4,
        SwashContent::SubpixelMask => return None,
    };
    let pixel_count = (width as usize).checked_mul(height as usize)?;
    let required = pixel_count.checked_mul(stride)?;
    if image.data.len() < required {
        return None;
    }
    let mask = image
        .data
        .chunks_exact(stride)
        .take(pixel_count)
        .map(|pixel| *pixel.last().unwrap_or(&0))
        .collect();
    Some((width, height, mask))
}

/// Dilate coverage by a disc of `radius` pixels (max filter, not stamping).
fn dilate(mask: &[u8], width: u32, height: u32, radius: u16) -> (u32, u32, Vec<u8>) {
    let radius = radius as i32;
    let out_width = width as i32 + 2 * radius;
    let out_height = height as i32 + 2 * radius;
    let disc: Vec<(i32, i32)> = (-radius..=radius)
        .flat_map(|dy| (-radius..=radius).map(move |dx| (dx, dy)))
        .filter(|(dx, dy)| dx * dx + dy * dy <= radius * radius)
        .collect();
    let mut out = vec![0u8; out_width as usize * out_height as usize];
    for (out_y, row) in out.chunks_exact_mut(out_width as usize).enumerate() {
        for (out_x, pixel) in row.iter_mut().enumerate() {
            let mut best = 0u8;
            for &(dx, dy) in &disc {
                let (x, y) = (out_x as i32 + dx - radius, out_y as i32 + dy - radius);
                if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
                    continue;
                }
                let cov = mask[y as usize * width as usize + x as usize];
                best = best.max(cov);
                if best == 255 {
                    break;
                }
            }
            *pixel = best;
        }
    }
    (out_width as u32, out_height as u32, out)
}

/// Build an exterior-ring outline mask (`silhouette - body`) so outline colour
/// does not bleed inside translucent glyph interiors.
fn exterior_ring(
    silhouette: &[u8],
    out_width: u32,
    out_height: u32,
    body: &[u8],
    body_width: u32,
    body_height: u32,
    pad: u32,
) -> Vec<u8> {
    let mut ring = silhouette.to_vec();
    let ow = out_width as usize;
    let bw = body_width as usize;
    let px = pad as usize;
    let py = pad as usize;
    for by in 0..(body_height as usize) {
        let oy = by + py;
        if oy >= out_height as usize {
            break;
        }
        for bx in 0..bw {
            let ox = bx + px;
            if ox < ow {
                let idx = oy * ow + ox;
                ring[idx] = ring[idx].saturating_sub(body[by * bw + bx]);
            }
        }
    }
    ring
}

pub(crate) fn glyph_masks(image: &SwashImage, outline_radius: u16) -> Option<GlyphMasks> {
    let (width, height, body) = coverage(image)?;
    let body_offset_x = image.placement.left;
    let body_offset_y = -image.placement.top;
    let radius = outline_radius as i32;
    let (outline_width, outline_height, outline, silhouette) = if outline_radius > 0 {
        let (w, h, sil) = dilate(&body, width, height, outline_radius);
        let ring = exterior_ring(&sil, w, h, &body, width, height, outline_radius as u32);
        (w, h, ring, sil)
    } else {
        (0, 0, Vec::new(), Vec::new())
    };
    Some(GlyphMasks {
        width,
        height,
        body,
        outline_width,
        outline_height,
        outline,
        silhouette,
        body_offset_x,
        body_offset_y,
        outline_offset_x: body_offset_x - radius,
        outline_offset_y: body_offset_y - radius,
    })
}

/// Shelf-packed atlas of glyph coverage masks. Create once and reuse across
/// frames; `generation` tells the uploader when the texture changed.
pub struct GlyphAtlas {
    size: u32,
    pixels: Vec<u8>,
    pen_x: u32,
    pen_y: u32,
    row_height: u32,
    entries: HashMap<AtlasKey, PackedGlyph>,
    generation: u32,
}

impl Default for GlyphAtlas {
    fn default() -> Self {
        Self::new(DEFAULT_ATLAS_SIZE)
    }
}

impl GlyphAtlas {
    /// Edge length is clamped to `64..=MAX_ATLAS_SIZE` to keep allocations bounded.
    pub fn new(size: u32) -> Self {
        let size = size.clamp(64, MAX_ATLAS_SIZE);
        Self {
            size,
            pixels: vec![0; size as usize * size as usize * 4],
            pen_x: 0,
            pen_y: 0,
            row_height: 0,
            entries: HashMap::new(),
            generation: 0,
        }
    }

    pub fn size(&self) -> u32 {
        self.size
    }

    /// Straight-alpha RGBA8 texture data for upload.
    pub fn rgba(&self) -> &[u8] {
        &self.pixels
    }

    /// Increments whenever pixels or dimensions change; skip upload when unchanged.
    pub fn generation(&self) -> u32 {
        self.generation
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains(&self, key: &AtlasKey) -> bool {
        self.entries.contains_key(key)
    }

    /// Drop every entry and restart packing (the texture must be re-uploaded).
    pub fn clear(&mut self) {
        self.pixels.fill(0);
        self.pen_x = 0;
        self.pen_y = 0;
        self.row_height = 0;
        self.entries.clear();
        self.generation = self.generation.wrapping_add(1);
    }

    /// Double the atlas edge length up to [`MAX_ATLAS_SIZE`], clearing existing entries.
    /// Returns `true` if the atlas grew.
    pub(crate) fn grow(&mut self) -> bool {
        if self.size >= MAX_ATLAS_SIZE {
            return false;
        }
        let next_size = self.size.saturating_mul(2).min(MAX_ATLAS_SIZE);
        self.size = next_size;
        self.pixels = vec![0; next_size as usize * next_size as usize * 4];
        self.pen_x = 0;
        self.pen_y = 0;
        self.row_height = 0;
        self.entries.clear();
        self.generation = self.generation.wrapping_add(1);
        true
    }

    /// Attempt to pack `image` without clearing existing entries on overflow, so
    /// a multi-glyph frame builder can clear/grow once and replay the whole frame.
    pub(crate) fn try_insert_no_evict(
        &mut self,
        key: AtlasKey,
        image: &SwashImage,
        outline_radius: u16,
    ) -> Result<PackedGlyph, InsertError> {
        if let Some(packed) = self.entries.get(&key) {
            return Ok(*packed);
        }
        let Some(masks) = glyph_masks(image, outline_radius) else {
            return Err(InsertError::UnsupportedContent);
        };
        if !Self::fits_in_max_atlas(&masks) {
            return Err(InsertError::GlyphTooLarge);
        }
        self.pack(&key, &masks).ok_or(InsertError::AtlasFull)
    }

    /// Single-glyph convenience helper: pack `image` under `key`, clearing or
    /// growing when full. Frame builders should prefer [`Self::try_insert_no_evict`]
    /// so earlier glyphs in the same frame are re-packed on overflow.
    #[cfg(test)]
    pub(crate) fn insert(
        &mut self,
        key: AtlasKey,
        image: &SwashImage,
        outline_radius: u16,
    ) -> Option<PackedGlyph> {
        match self.try_insert_no_evict(key, image, outline_radius) {
            Ok(packed) => Some(packed),
            Err(InsertError::UnsupportedContent | InsertError::GlyphTooLarge) => None,
            Err(InsertError::AtlasFull) => {
                self.clear();
                loop {
                    if let Ok(packed) = self.try_insert_no_evict(key, image, outline_radius) {
                        return Some(packed);
                    }
                    if !self.grow() {
                        return None;
                    }
                }
            }
        }
    }

    fn fits_in_max_atlas(masks: &GlyphMasks) -> bool {
        let max_dim = MAX_ATLAS_SIZE.saturating_sub(1);
        if masks.width > max_dim || masks.height > max_dim {
            return false;
        }
        if masks.has_outline() && (masks.outline_width > max_dim || masks.outline_height > max_dim)
        {
            return false;
        }
        true
    }

    fn pack(&mut self, key: &AtlasKey, masks: &GlyphMasks) -> Option<PackedGlyph> {
        let saved_pen = (self.pen_x, self.pen_y, self.row_height);

        let Some(mut body) = self.alloc(masks.width, masks.height) else {
            (self.pen_x, self.pen_y, self.row_height) = saved_pen;
            return None;
        };
        body.offset_x = masks.body_offset_x;
        body.offset_y = masks.body_offset_y;

        let (outline, silhouette) = if masks.has_outline() {
            let Some(mut ring_rect) = self.alloc(masks.outline_width, masks.outline_height) else {
                (self.pen_x, self.pen_y, self.row_height) = saved_pen;
                return None;
            };
            let Some(mut sil_rect) = self.alloc(masks.outline_width, masks.outline_height) else {
                (self.pen_x, self.pen_y, self.row_height) = saved_pen;
                return None;
            };
            ring_rect.offset_x = masks.outline_offset_x;
            ring_rect.offset_y = masks.outline_offset_y;
            sil_rect.offset_x = masks.outline_offset_x;
            sil_rect.offset_y = masks.outline_offset_y;
            (Some(ring_rect), Some(sil_rect))
        } else {
            (None, None)
        };

        self.write(body, &masks.body);
        if let Some(rect) = outline {
            self.write(rect, &masks.outline);
        }
        if let Some(rect) = silhouette {
            self.write(rect, &masks.silhouette);
        }

        let packed = PackedGlyph {
            body,
            outline,
            silhouette,
        };
        self.entries.insert(*key, packed);
        self.generation = self.generation.wrapping_add(1);
        Some(packed)
    }

    fn alloc(&mut self, width: u32, height: u32) -> Option<GlyphRect> {
        // `+1` gutter on each axis prevents sampling neighbours after filtering.
        let width = width.checked_add(1)?;
        let height = height.checked_add(1)?;
        if width > self.size || height > self.size {
            return None;
        }
        if self.pen_x + width > self.size {
            self.pen_x = 0;
            self.pen_y += self.row_height;
            self.row_height = 0;
        }
        if self.pen_y + height > self.size {
            return None;
        }
        let rect = GlyphRect {
            x: self.pen_x,
            y: self.pen_y,
            width: width - 1,
            height: height - 1,
            offset_x: 0,
            offset_y: 0,
        };
        self.pen_x += width;
        self.row_height = self.row_height.max(height);
        Some(rect)
    }

    fn write(&mut self, rect: GlyphRect, mask: &[u8]) {
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        for (row, cov) in mask
            .chunks_exact(rect.width as usize)
            .take(rect.height as usize)
            .enumerate()
        {
            let start = ((rect.y as usize + row) * self.size as usize + rect.x as usize) * 4;
            for (column, &alpha) in cov.iter().enumerate() {
                let index = start + column * 4;
                self.pixels[index] = 255;
                self.pixels[index + 1] = 255;
                self.pixels[index + 2] = 255;
                self.pixels[index + 3] = alpha;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(width: u32, height: u32, data: Vec<u8>) -> SwashImage {
        let mut image = SwashImage::new();
        image.placement.width = width;
        image.placement.height = height;
        image.data = data;
        image
    }

    #[test]
    fn dilate_expands_a_disc_without_filling_corners() {
        std::env::set_var("NOVA_MUTE", "1");
        let (width, height, mask) = dilate(&[0, 0, 0, 0, 255, 0, 0, 0, 0], 3, 3, 1);
        assert_eq!((width, height), (5, 5));
        assert_eq!(mask[2 * 5 + 2], 255);
        assert_eq!(mask[7], 255);
        assert_eq!(mask[0], 0, "diagonal corners are outside the disc");
    }

    #[test]
    fn exterior_ring_clears_opaque_body_interior_while_keeping_silhouette_for_shadow() {
        std::env::set_var("NOVA_MUTE", "1");
        let glyph = image(3, 3, vec![0, 0, 0, 0, 255, 0, 0, 0, 0]);
        let masks = glyph_masks(&glyph, 1).unwrap();
        assert_eq!((masks.outline_width, masks.outline_height), (5, 5));
        // Center pixel (2, 2) has body == 255 -> exterior ring == 0, silhouette == 255.
        assert_eq!(masks.outline[2 * 5 + 2], 0);
        assert_eq!(masks.silhouette[2 * 5 + 2], 255);
        // Adjacent ring pixel (2, 1) has body == 0 -> exterior ring == 255.
        assert_eq!(masks.outline[5 + 2], 255);
    }

    #[test]
    fn atlas_packs_bakes_and_reuses_masks() {
        std::env::set_var("NOVA_MUTE", "1");
        let mut atlas = GlyphAtlas::new(64);
        let key = AtlasKey::new(
            CacheKey::new(
                fontdb::ID::dummy(),
                0,
                16.0,
                (0.0, 0.0),
                fontdb::Weight::NORMAL,
                cosmic_text::CacheKeyFlags::empty(),
            )
            .0,
            1,
        );
        let glyph = image(3, 3, vec![0, 0, 0, 0, 255, 0, 0, 0, 0]);
        let packed = atlas.insert(key, &glyph, 1).unwrap();
        let outline = packed.outline.unwrap();
        let silhouette = packed.silhouette.unwrap();
        assert_eq!((outline.width, outline.height), (5, 5));
        assert_eq!((silhouette.width, silhouette.height), (5, 5));
        assert_eq!(atlas.len(), 1);
        assert_eq!(atlas.generation(), 1);

        let generation = atlas.generation();
        assert_eq!(atlas.insert(key, &glyph, 1).unwrap().body, packed.body);
        assert_eq!(atlas.generation(), generation, "cache hit must not rewrite");

        let rgba = atlas.rgba();
        assert_eq!(rgba.len(), 64 * 64 * 4);
        let alpha_at = |rect: GlyphRect, x: u32, y: u32| {
            rgba[((rect.y + y) as usize * 64 + (rect.x + x) as usize) * 4 + 3]
        };
        assert_eq!(alpha_at(packed.body, 1, 1), 255);
        assert_eq!(alpha_at(outline, 2, 1), 255);
        assert_eq!(
            alpha_at(outline, 2, 2),
            0,
            "exterior-ring outline is hollow under opaque center"
        );
        assert_eq!(
            alpha_at(silhouette, 2, 2),
            255,
            "shadow silhouette retains center coverage"
        );

        atlas.clear();
        assert!(atlas.is_empty());
        assert_eq!(atlas.generation(), generation + 1);
    }

    #[test]
    fn colour_glyph_uses_alpha_and_subpixel_masks_are_rejected() {
        std::env::set_var("NOVA_MUTE", "1");
        let colour = image(1, 1, vec![255, 0, 0, 128]);
        let mut raster = SwashImage::new();
        raster.content = SwashContent::Color;
        raster.placement.width = 1;
        raster.placement.height = 1;
        raster.data = colour.data;
        assert_eq!(glyph_masks(&raster, 0).unwrap().body, vec![128]);

        raster.content = SwashContent::SubpixelMask;
        assert!(glyph_masks(&raster, 0).is_none());
    }
}

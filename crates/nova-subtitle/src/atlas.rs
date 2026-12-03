//! GPU-ready RGBA glyph atlas.
//!
//! Masks are packed into one straight-alpha RGBA8 texture (white RGB, coverage
//! in alpha) so a GPU can tint each glyph with the body/outline/shadow colours
//! carried by [`AtlasFrame`]. One-pixel gutters keep bilinear sampling from
//! bleeding between cells.

use crate::model::Rgba;
use cosmic_text::{CacheKey, SwashContent, SwashImage};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

/// Default atlas edge length in pixels.
pub const DEFAULT_ATLAS_SIZE: u32 = 1024;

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
        let size = atlas_size as f32;
        (
            self.x as f32 / size,
            self.y as f32 / size,
            (self.x + self.width) as f32 / size,
            (self.y + self.height) as f32 / size,
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PackedGlyph {
    pub body: GlyphRect,
    pub outline: Option<GlyphRect>,
}

/// One glyph draw command: three layered quads share the packed masks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AtlasGlyph {
    pub body: GlyphRect,
    pub outline: Option<GlyphRect>,
    /// Glyph origin in canvas pixels; add a rect's `offset_*` to place a quad.
    pub x: i32,
    pub y: i32,
    /// Shadow displacement from the body/outline quad.
    pub shadow_dx: i32,
    pub shadow_dy: i32,
    pub colour: Rgba,
    pub outline_colour: Rgba,
    pub shadow_colour: Rgba,
}

/// A solid decoration rectangle (underline/strikeout).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtlasDecoration {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub colour: Rgba,
}

/// Everything a GPU needs for one laid-out cue, in canvas pixels.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AtlasFrame {
    pub glyphs: Vec<AtlasGlyph>,
    pub decorations: Vec<AtlasDecoration>,
}

/// Coverage masks for a glyph and its optional dilated outline.
pub(crate) struct GlyphMasks {
    pub width: u32,
    pub height: u32,
    pub body: Vec<u8>,
    pub outline_width: u32,
    pub outline_height: u32,
    pub outline: Vec<u8>,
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
    if image.data.len() < width as usize * height as usize * stride {
        return None;
    }
    let mask = image
        .data
        .chunks_exact(stride)
        .take(width as usize * height as usize)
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
                let coverage = mask[y as usize * width as usize + x as usize];
                best = best.max(coverage);
                if best == 255 {
                    break;
                }
            }
            *pixel = best;
        }
    }
    (out_width as u32, out_height as u32, out)
}

pub(crate) fn glyph_masks(image: &SwashImage, outline_radius: u16) -> Option<GlyphMasks> {
    let (width, height, body) = coverage(image)?;
    let body_offset_x = image.placement.left;
    let body_offset_y = -image.placement.top;
    let radius = outline_radius as i32;
    let (outline_width, outline_height, outline) = if outline_radius > 0 {
        let (w, h, mask) = dilate(&body, width, height, outline_radius);
        (w, h, mask)
    } else {
        (0, 0, Vec::new())
    };
    Some(GlyphMasks {
        width,
        height,
        body,
        outline_width,
        outline_height,
        outline,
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
    /// Edge length is clamped to 64..=2048 to keep the allocation bounded.
    pub fn new(size: u32) -> Self {
        let size = size.clamp(64, 2048);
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

    /// Increments whenever pixels change; skip the upload when it is unchanged.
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

    /// Pack `image` under `key`, retrying from an empty atlas when full.
    pub(crate) fn insert(
        &mut self,
        key: AtlasKey,
        image: &SwashImage,
        outline_radius: u16,
    ) -> Option<PackedGlyph> {
        if let Some(packed) = self.entries.get(&key) {
            return Some(*packed);
        }
        let masks = glyph_masks(image, outline_radius)?;
        if let Some(packed) = self.pack(&key, &masks) {
            return Some(packed);
        }
        self.clear();
        self.pack(&key, &masks)
    }

    fn pack(&mut self, key: &AtlasKey, masks: &GlyphMasks) -> Option<PackedGlyph> {
        let mut body = self.alloc(masks.width, masks.height)?;
        body.offset_x = masks.body_offset_x;
        body.offset_y = masks.body_offset_y;
        self.write(body, &masks.body);
        let outline = if masks.has_outline() {
            let mut rect = self.alloc(masks.outline_width, masks.outline_height)?;
            rect.offset_x = masks.outline_offset_x;
            rect.offset_y = masks.outline_offset_y;
            self.write(rect, &masks.outline);
            Some(rect)
        } else {
            None
        };
        let packed = PackedGlyph { body, outline };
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
        for (row, coverage) in mask
            .chunks_exact(rect.width as usize)
            .take(rect.height as usize)
            .enumerate()
        {
            let start = ((rect.y as usize + row) * self.size as usize + rect.x as usize) * 4;
            for (column, &alpha) in coverage.iter().enumerate() {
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
        let (width, height, mask) = dilate(&[0, 0, 0, 0, 255, 0, 0, 0, 0], 3, 3, 1);
        assert_eq!((width, height), (5, 5));
        assert_eq!(mask[2 * 5 + 2], 255);
        assert_eq!(mask[7], 255);
        assert_eq!(mask[0], 0, "diagonal corners are outside the disc");
    }

    #[test]
    fn atlas_packs_bakes_and_reuses_masks() {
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
        assert_eq!((outline.width, outline.height), (5, 5));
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

        atlas.clear();
        assert!(atlas.is_empty());
        assert_eq!(atlas.generation(), generation + 1);
    }

    #[test]
    fn colour_glyph_uses_alpha_and_subpixel_masks_are_rejected() {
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

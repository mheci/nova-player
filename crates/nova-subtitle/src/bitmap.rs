//! RGBA canvas and pure-Rust PNG output.

use crate::model::Rgba;
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bitmap {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Bitmap {
    /// Allocate an RGBA canvas filled with `fill`.
    ///
    /// Returns `None` when `width * height * 4` overflows `usize` or the
    /// allocation cannot be reserved. A zero-sized canvas is valid.
    pub fn new(width: u32, height: u32, fill: Rgba) -> Option<Self> {
        let pixel_count = (width as usize).checked_mul(height as usize)?;
        let byte_len = pixel_count.checked_mul(4)?;
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(byte_len).ok()?;
        for _ in 0..pixel_count {
            pixels.extend_from_slice(&[fill.r, fill.g, fill.b, fill.a]);
        }
        Some(Self {
            width,
            height,
            pixels,
        })
    }

    /// Wrap an existing RGBA8 buffer (for example, a GPU atlas snapshot).
    pub fn from_rgba(width: u32, height: u32, pixels: Vec<u8>) -> Option<Self> {
        let byte_len = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        (pixels.len() == byte_len).then_some(Self {
            width,
            height,
            pixels,
        })
    }

    pub fn rgba(&self) -> &[u8] {
        &self.pixels
    }

    pub fn non_transparent_pixels(&self) -> usize {
        self.pixels
            .iter()
            .skip(3)
            .step_by(4)
            .filter(|&&a| a > 0)
            .count()
    }

    /// Tight bounding box of pixels with alpha > 0: `(x, y, width, height)`.
    pub fn content_bounds(&self) -> Option<(u32, u32, u32, u32)> {
        let mut min_x = self.width;
        let mut min_y = self.height;
        let mut max_x = 0;
        let mut max_y = 0;
        let mut found = false;
        for y in 0..self.height {
            for x in 0..self.width {
                if self
                    .pixel(x as i32, y as i32)
                    .is_some_and(|pixel| pixel.a > 0)
                {
                    found = true;
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        found.then(|| (min_x, min_y, max_x - min_x + 1, max_y - min_y + 1))
    }

    /// Read one pixel, or `None` for negative or out-of-range coordinates.
    pub fn pixel(&self, x: i32, y: i32) -> Option<Rgba> {
        let x = u32::try_from(x).ok()?;
        let y = u32::try_from(y).ok()?;
        if x >= self.width || y >= self.height {
            return None;
        }
        let index = (y as usize)
            .checked_mul(self.width as usize)?
            .checked_add(x as usize)?
            .checked_mul(4)?;
        let pixels = self.pixels.get(index..index.checked_add(4)?)?;
        Some(Rgba {
            r: pixels[0],
            g: pixels[1],
            b: pixels[2],
            a: pixels[3],
        })
    }

    pub(crate) fn blend(&mut self, x: i32, y: i32, colour: Rgba) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let source_alpha = colour.a as u32;
        if source_alpha == 0 {
            return;
        }
        let index = (y as usize * self.width as usize + x as usize) * 4;
        let dest_alpha = self.pixels[index + 3] as u32;
        let out_alpha = source_alpha + dest_alpha * (255 - source_alpha) / 255;
        if out_alpha == 0 {
            return;
        }
        let dest_weight = dest_alpha * (255 - source_alpha) / 255;
        for (offset, source) in [colour.r, colour.g, colour.b].into_iter().enumerate() {
            let dest = self.pixels[index + offset] as u32;
            self.pixels[index + offset] =
                ((source as u32 * source_alpha + dest * dest_weight) / out_alpha) as u8;
        }
        self.pixels[index + 3] = out_alpha as u8;
    }

    /// Crop a sub-rectangle `(x, y, width, height)` out of this bitmap.
    pub fn crop(&self, x: u32, y: u32, width: u32, height: u32) -> Option<Self> {
        if x.checked_add(width)? > self.width || y.checked_add(height)? > self.height {
            return None;
        }
        let mut out = Self::new(width, height, Rgba::TRANSPARENT)?;
        let row_bytes = (width as usize).checked_mul(4)?;
        for row in 0..height {
            let src_off = (((y + row) as usize) * (self.width as usize) + (x as usize)) * 4;
            let dst_off = (row as usize) * row_bytes;
            out.pixels[dst_off..dst_off + row_bytes]
                .copy_from_slice(&self.pixels[src_off..src_off + row_bytes]);
        }
        Some(out)
    }

    /// Alpha-blend a straight-alpha RGBA8 source image onto this bitmap at `(dst_x, dst_y)`.
    pub fn composite_rgba(
        &mut self,
        dst_x: i32,
        dst_y: i32,
        src_width: u32,
        src_height: u32,
        src_rgba: &[u8],
    ) {
        let expected = (src_width as usize)
            .saturating_mul(src_height as usize)
            .saturating_mul(4);
        if src_rgba.len() < expected {
            return;
        }
        for sy in 0..src_height {
            let py = dst_y + sy as i32;
            if py < 0 || py >= self.height as i32 {
                continue;
            }
            for sx in 0..src_width {
                let px = dst_x + sx as i32;
                if px < 0 || px >= self.width as i32 {
                    continue;
                }
                let off = ((sy as usize) * (src_width as usize) + (sx as usize)) * 4;
                let a = src_rgba[off + 3];
                if a == 0 {
                    continue;
                }
                self.blend(
                    px,
                    py,
                    Rgba::with_alpha(src_rgba[off], src_rgba[off + 1], src_rgba[off + 2], a),
                );
            }
        }
    }

    /// Encode as 8-bit RGBA PNG using the pure-Rust `png` crate.
    pub fn write_png(&self, path: impl AsRef<Path>) -> Result<(), Box<dyn std::error::Error>> {
        let file = BufWriter::new(File::create(path)?);
        let mut encoder = png::Encoder::new(file, self.width, self.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&self.pixels)?;
        writer.finish()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blends_source_over_dest_and_clips_out_of_bounds() {
        let mut bitmap = Bitmap::new(2, 2, Rgba::TRANSPARENT).unwrap();
        bitmap.blend(0, 0, Rgba::with_alpha(255, 0, 0, 128));
        let pixel = bitmap.pixel(0, 0).unwrap();
        assert_eq!(pixel.a, 128);
        assert!(pixel.r > 250);

        bitmap.blend(1, 1, Rgba::with_alpha(0, 255, 0, 128));
        bitmap.blend(-1, 0, Rgba::WHITE);
        bitmap.blend(2, 0, Rgba::WHITE);
        assert_eq!(bitmap.pixel(1, 1).unwrap().a, 128);
        assert_eq!(bitmap.non_transparent_pixels(), 2);
        assert_eq!(bitmap.content_bounds(), Some((0, 0, 2, 2)));
    }

    #[test]
    fn opaque_destination_keeps_alpha_full() {
        let mut bitmap = Bitmap::new(1, 1, Rgba::rgb(0, 0, 255)).unwrap();
        bitmap.blend(0, 0, Rgba::with_alpha(255, 0, 0, 128));
        let pixel = bitmap.pixel(0, 0).unwrap();
        assert_eq!(pixel.a, 255);
        assert!(pixel.r > 100 && pixel.b > 100);
    }

    #[test]
    fn rejects_dimensions_that_overflow() {
        assert!(Bitmap::new(u32::MAX, u32::MAX, Rgba::WHITE).is_none());
        assert!(Bitmap::new(0, 0, Rgba::WHITE).is_some());
    }

    #[test]
    fn pixel_returns_none_outside_the_canvas() {
        let bitmap = Bitmap::new(2, 2, Rgba::BLACK).unwrap();
        assert!(bitmap.pixel(-1, 0).is_none());
        assert!(bitmap.pixel(0, -1).is_none());
        assert!(bitmap.pixel(0, 0).is_some());
        assert!(bitmap.pixel(1, 1).is_some());
        assert!(bitmap.pixel(2, 0).is_none());
        assert!(bitmap.pixel(0, 2).is_none());
        assert!(bitmap.pixel(2, 2).is_none());
        assert!(bitmap.pixel(i32::MAX, i32::MAX).is_none());
    }
}

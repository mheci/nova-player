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
    pub fn new(width: u32, height: u32, fill: Rgba) -> Self {
        let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
        for _ in 0..width as usize * height as usize {
            pixels.extend_from_slice(&[fill.r, fill.g, fill.b, fill.a]);
        }
        Self {
            width,
            height,
            pixels,
        }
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
                if self.pixel(x, y).a > 0 {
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

    pub fn pixel(&self, x: u32, y: u32) -> Rgba {
        let index = (y as usize * self.width as usize + x as usize) * 4;
        Rgba {
            r: self.pixels[index],
            g: self.pixels[index + 1],
            b: self.pixels[index + 2],
            a: self.pixels[index + 3],
        }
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
        let mut bitmap = Bitmap::new(2, 2, Rgba::TRANSPARENT);
        bitmap.blend(0, 0, Rgba::with_alpha(255, 0, 0, 128));
        let pixel = bitmap.pixel(0, 0);
        assert_eq!(pixel.a, 128);
        assert!(pixel.r > 250);

        bitmap.blend(1, 1, Rgba::with_alpha(0, 255, 0, 128));
        bitmap.blend(-1, 0, Rgba::WHITE);
        bitmap.blend(2, 0, Rgba::WHITE);
        assert_eq!(bitmap.pixel(1, 1).a, 128);
        assert_eq!(bitmap.non_transparent_pixels(), 2);
        assert_eq!(bitmap.content_bounds(), Some((0, 0, 2, 2)));
    }

    #[test]
    fn opaque_destination_keeps_alpha_full() {
        let mut bitmap = Bitmap::new(1, 1, Rgba::rgb(0, 0, 255));
        bitmap.blend(0, 0, Rgba::with_alpha(255, 0, 0, 128));
        let pixel = bitmap.pixel(0, 0);
        assert_eq!(pixel.a, 255);
        assert!(pixel.r > 100 && pixel.b > 100);
    }
}

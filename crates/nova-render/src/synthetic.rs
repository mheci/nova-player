//! Two synthetic YUV420p frames, generated once on the CPU at startup.
//!
//! The probe uploads these planes as textures and does all per-frame color
//! conversion in WGSL. Nothing here runs per presented frame.

/// Planar YUV420p frame using limited-range BT.709 coefficients.
pub struct YuvFrame {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

const BARS: [[u8; 3]; 7] = [
    [191, 191, 191],
    [191, 191, 0],
    [0, 191, 191],
    [0, 191, 0],
    [191, 0, 191],
    [191, 0, 0],
    [0, 0, 191],
];

/// Build one of two test patterns. `variant` is 0 or 1; the two differ in bar
/// order and in the position of the white block in the bottom band.
pub fn synthetic_frame(width: u32, height: u32, variant: u8) -> YuvFrame {
    assert!(width >= 1 && height >= 1, "frame must be at least 1x1");

    let mut y = vec![0u8; (width * height) as usize];
    for row in 0..height {
        for col in 0..width {
            let rgb = pattern_rgb(col, row, width, height, variant);
            y[(row * width + col) as usize] = rgb_to_yuv709(rgb)[0];
        }
    }

    let cw = width.div_ceil(2);
    let ch = height.div_ceil(2);
    let mut u = vec![0u8; (cw * ch) as usize];
    let mut v = vec![0u8; (cw * ch) as usize];
    for row in 0..ch {
        for col in 0..cw {
            let mut sum = [0u32; 3];
            for dy in 0..2 {
                for dx in 0..2 {
                    let rgb = pattern_rgb(
                        (col * 2 + dx).min(width - 1),
                        (row * 2 + dy).min(height - 1),
                        width,
                        height,
                        variant,
                    );
                    for channel in 0..3 {
                        sum[channel] += rgb[channel] as u32;
                    }
                }
            }
            let rgb = [(sum[0] / 4) as u8, (sum[1] / 4) as u8, (sum[2] / 4) as u8];
            let converted = rgb_to_yuv709(rgb);
            u[(row * cw + col) as usize] = converted[1];
            v[(row * cw + col) as usize] = converted[2];
        }
    }

    YuvFrame {
        width,
        height,
        y,
        u,
        v,
    }
}

fn pattern_rgb(x: u32, y: u32, width: u32, height: u32, variant: u8) -> [u8; 3] {
    if y >= height * 3 / 4 {
        let block = if variant == 0 {
            (width / 20, width * 7 / 20)
        } else {
            (width * 13 / 20, width * 19 / 20)
        };
        if x >= block.0 && x < block.1 {
            return [235, 235, 235];
        }
        let ramp = (x * 255 / width.max(1)) as u8;
        return [ramp / 4, ramp / 4, ramp / 4];
    }

    let index = (x * 7 / width.max(1)) as usize;
    let index = if variant == 0 {
        index
    } else {
        6usize.saturating_sub(index)
    };
    BARS[index.min(6)]
}

/// Limited-range BT.709 RGB -> YCbCr, matching the WGSL inverse.
pub fn rgb_to_yuv709(rgb: [u8; 3]) -> [u8; 3] {
    let r = rgb[0] as f64 / 255.0;
    let g = rgb[1] as f64 / 255.0;
    let b = rgb[2] as f64 / 255.0;
    let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let cb = (b - luma) / 1.8556;
    let cr = (r - luma) / 1.5748;
    [
        (16.0 + 219.0 * luma).round().clamp(0.0, 255.0) as u8,
        (128.0 + 224.0 * cb).round().clamp(0.0, 255.0) as u8,
        (128.0 + 224.0 * cr).round().clamp(0.0, 255.0) as u8,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_close(actual: u8, expected: u8) {
        let delta = (actual as i32 - expected as i32).abs();
        assert!(delta <= 1, "expected {expected}, got {actual}");
    }

    #[test]
    fn known_bt709_colors() {
        assert_close(rgb_to_yuv709([255, 255, 255])[0], 235);
        assert_close(rgb_to_yuv709([255, 255, 255])[1], 128);
        assert_close(rgb_to_yuv709([255, 255, 255])[2], 128);

        assert_close(rgb_to_yuv709([0, 0, 0])[0], 16);
        assert_close(rgb_to_yuv709([0, 0, 0])[1], 128);
        assert_close(rgb_to_yuv709([0, 0, 0])[2], 128);

        assert_close(rgb_to_yuv709([255, 0, 0])[0], 63);
        assert_close(rgb_to_yuv709([255, 0, 0])[1], 102);
        assert_close(rgb_to_yuv709([255, 0, 0])[2], 240);
    }

    #[test]
    fn planes_have_yuv420_dimensions() {
        let frame = synthetic_frame(64, 36, 0);
        assert_eq!(frame.y.len(), 64 * 36);
        assert_eq!(frame.u.len(), 32 * 18);
        assert_eq!(frame.v.len(), 32 * 18);
        assert_eq!((frame.width, frame.height), (64, 36));
    }

    #[test]
    fn odd_dimensions_use_div_ceil() {
        let frame = synthetic_frame(5, 5, 0);
        assert_eq!(frame.y.len(), 25);
        assert_eq!(frame.u.len(), 3 * 3);
        assert_eq!(frame.v.len(), 3 * 3);
    }

    #[test]
    fn generated_values_stay_in_limited_range() {
        for variant in 0..2 {
            let frame = synthetic_frame(64, 36, variant);
            assert!(frame.y.iter().all(|&v| (16..=235).contains(&v)));
            assert!(frame.u.iter().all(|&v| (16..=240).contains(&v)));
            assert!(frame.v.iter().all(|&v| (16..=240).contains(&v)));
        }
    }

    #[test]
    fn variants_are_visually_distinct() {
        let a = synthetic_frame(64, 36, 0);
        let b = synthetic_frame(64, 36, 1);
        assert_ne!(a.y, b.y);
        assert_ne!(a.u, b.u);
        assert_ne!(a.v, b.v);
    }
}

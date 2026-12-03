//! Shared Arctic Bloom palette for the GPUI front ends.
//!
//! Values are sRGB hex triplets; GPUI callers pass them through `rgb`/`rgba`.
//! Video surfaces stay true black and are deliberately not themed here.

pub const BG: u32 = 0x0B0F18;
pub const SURFACE: u32 = 0x151B26;
pub const SURFACE_ALT: u32 = 0x1B2331;
pub const SURFACE_HOVER: u32 = 0x232D3E;
pub const BORDER: u32 = 0x2B3547;

pub const TEXT: u32 = 0xE6FBFF;
pub const TEXT_DIM: u32 = 0x9AAFC4;
pub const MUTED: u32 = 0x7086A0;

pub const ACCENT: u32 = 0x2861FF;
pub const ACCENT_HOVER: u32 = 0x4A7BFF;
pub const FOCUS: u32 = 0x7EE6FF;
pub const SECONDARY: u32 = 0xC9A6FF;
pub const ON_ACCENT: u32 = 0xE6FBFF;
pub const DANGER: u32 = 0xFF6B7A;

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(value: u32) -> f64 {
        let c = (value & 0xFF) as f64 / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    fn luminance(color: u32) -> f64 {
        0.2126 * channel(color >> 16) + 0.7152 * channel(color >> 8) + 0.0722 * channel(color)
    }

    fn contrast(a: u32, b: u32) -> f64 {
        let (hi, lo) = if luminance(a) >= luminance(b) {
            (luminance(a), luminance(b))
        } else {
            (luminance(b), luminance(a))
        };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn text_is_aaa_on_dark_surfaces() {
        assert!(contrast(TEXT, BG) >= 7.0, "TEXT on BG");
        assert!(contrast(TEXT, SURFACE) >= 7.0, "TEXT on SURFACE");
    }

    #[test]
    fn secondary_text_is_aa() {
        assert!(contrast(TEXT_DIM, SURFACE) >= 4.5, "TEXT_DIM on SURFACE");
        assert!(contrast(ON_ACCENT, ACCENT) >= 4.5, "ON_ACCENT on ACCENT");
        assert!(contrast(SECONDARY, SURFACE) >= 4.5, "SECONDARY on SURFACE");
    }

    #[test]
    fn focus_is_visible_on_surface() {
        assert!(contrast(FOCUS, SURFACE) >= 3.0, "FOCUS on SURFACE");
    }
}

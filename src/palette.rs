//! Shared Arctic Bloom palette for the GPUI front ends.
//!
//! Values are sRGB hex triplets; GPUI callers pass them through `rgb`/`rgba`.
//! Video surfaces stay true black and are deliberately not themed here.

pub const BG: u32 = 0x0B0F18;
pub const SURFACE: u32 = 0x151B26;
pub const SURFACE_ALT: u32 = 0x1B2331;
pub const SURFACE_HOVER: u32 = 0x232D3E;
pub const SURFACE_DISABLED: u32 = 0x111825;
pub const BORDER: u32 = 0x2B3547;

pub const TEXT: u32 = 0xE6FBFF;
pub const TEXT_DIM: u32 = 0x9AAFC4;
pub const MUTED: u32 = 0x8298B2;
/// Foreground for light fills (`ON_ACCENT`); light shell text fails there.
pub const ON_LIGHT: u32 = 0x0B0F18;
pub const ON_LIGHT_DIM: u32 = 0x4A5D75;

pub const ACCENT: u32 = 0x2861FF;
pub const ACCENT_HOVER: u32 = 0x1F4FE0;
/// Accent for text/labels; `ACCENT` stays for fills.
pub const ACCENT_TEXT: u32 = 0x6F9BFF;
pub const FOCUS: u32 = 0x7EE6FF;
pub const SECONDARY: u32 = 0xC9A6FF;
pub const ON_ACCENT: u32 = 0xE6FBFF;
pub const DANGER: u32 = 0xFF6B7A;
pub const ON_DANGER: u32 = 0x2A0E14;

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

    const SURFACES: [u32; 4] = [BG, SURFACE, SURFACE_ALT, SURFACE_HOVER];

    #[test]
    fn text_is_aaa_on_dark_surfaces() {
        assert!(contrast(TEXT, BG) >= 7.0, "TEXT on BG");
        assert!(contrast(TEXT, SURFACE) >= 7.0, "TEXT on SURFACE");
    }

    #[test]
    fn dim_text_passes_on_every_surface() {
        for surface in SURFACES {
            assert!(
                contrast(TEXT_DIM, surface) >= 4.5,
                "TEXT_DIM on {surface:#08x}"
            );
            assert!(contrast(MUTED, surface) >= 4.5, "MUTED on {surface:#08x}");
        }
    }

    #[test]
    fn accent_text_passes_on_dark_surfaces() {
        for surface in [BG, SURFACE, SURFACE_ALT] {
            assert!(
                contrast(ACCENT_TEXT, surface) >= 4.5,
                "ACCENT_TEXT on {surface:#08x}"
            );
        }
        assert!(contrast(FOCUS, SURFACE) >= 3.0, "FOCUS on SURFACE");
        assert!(contrast(SECONDARY, SURFACE) >= 4.5, "SECONDARY on SURFACE");
    }

    #[test]
    fn accent_fills_have_readable_foreground() {
        assert!(contrast(ON_ACCENT, ACCENT) >= 4.5, "ON_ACCENT on ACCENT");
        assert!(
            contrast(ON_ACCENT, ACCENT_HOVER) >= 4.5,
            "ON_ACCENT on ACCENT_HOVER"
        );
        assert!(
            luminance(ACCENT_HOVER) != luminance(ACCENT),
            "hover must stay distinct from the base fill"
        );
    }

    #[test]
    fn light_auth_surface_uses_dark_foreground() {
        assert!(
            contrast(TEXT, ON_ACCENT) < 4.5,
            "TEXT on ON_ACCENT is unreadable"
        );
        assert!(
            contrast(ON_LIGHT, ON_ACCENT) >= 4.5,
            "ON_LIGHT on ON_ACCENT"
        );
        assert!(
            contrast(ON_LIGHT_DIM, ON_ACCENT) >= 4.5,
            "ON_LIGHT_DIM on ON_ACCENT"
        );
    }

    #[test]
    fn danger_fill_uses_dark_foreground() {
        assert!(contrast(TEXT, DANGER) < 4.5, "TEXT on DANGER is unreadable");
        assert!(contrast(ON_DANGER, DANGER) >= 4.5, "ON_DANGER on DANGER");
    }

    #[test]
    fn disabled_surface_is_darker_than_normal() {
        for surface in [SURFACE_ALT, SURFACE_HOVER] {
            assert!(
                luminance(SURFACE_DISABLED) < luminance(surface),
                "SURFACE_DISABLED must be darker than {surface:#08x}"
            );
        }
    }
}

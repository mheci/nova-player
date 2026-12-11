//! Video quality, resampling kernel, colorimetry, Video EQ, debanding, and
//! dithering configuration plus CPU reference math matching `video_hq.wgsl`.

use std::f32::consts::PI;

/// Selectable GPU / CPU image resampling filter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ScalerKind {
    /// Fast hardware bilinear interpolation (2x2 footprint).
    Bilinear,
    /// Catmull-Rom cubic B-spline (4x4 footprint, B=0, C=0.5).
    BicubicCatmullRom,
    /// Windowed sinc Lanczos3 (6x6 footprint, crisp detail preservation).
    Lanczos3,
    /// MPV/AviSynth Spline36 piecewise cubic (6x6 footprint, crisp with low ringing).
    #[default]
    Spline36,
}

impl ScalerKind {
    /// Shader selector integer matching `video_hq.wgsl`.
    pub const fn shader_id(self) -> u32 {
        match self {
            Self::Bilinear => 0,
            Self::BicubicCatmullRom => 1,
            Self::Lanczos3 => 2,
            Self::Spline36 => 3,
        }
    }

    /// Filter half-width in texels (1 = 2-tap, 2 = 4-tap, 3 = 6-tap).
    pub const fn tap_radius(self) -> i32 {
        match self {
            Self::Bilinear => 1,
            Self::BicubicCatmullRom => 2,
            Self::Lanczos3 | Self::Spline36 => 3,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Bilinear => "bilinear",
            Self::BicubicCatmullRom => "bicubic-catmull-rom",
            Self::Lanczos3 => "lanczos3",
            Self::Spline36 => "spline36",
        }
    }
}

/// YCbCr color matrix (NCL coefficients).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ColorMatrix {
    /// ITU-R BT.601 (SD: Kr=0.299, Kb=0.114).
    Bt601,
    /// ITU-R BT.709 (HD: Kr=0.2126, Kb=0.0722).
    #[default]
    Bt709,
    /// ITU-R BT.2020 NCL (UHD/HDR: Kr=0.2627, Kb=0.0593).
    Bt2020,
}

impl ColorMatrix {
    /// Shader selector integer matching `video_hq.wgsl`.
    pub const fn shader_id(self) -> u32 {
        match self {
            Self::Bt601 => 0,
            Self::Bt709 => 1,
            Self::Bt2020 => 2,
        }
    }

    /// Luma weights `[Kr, Kg, Kb]` for this matrix.
    pub const fn luma_weights(self) -> [f32; 3] {
        match self {
            Self::Bt601 => [0.299, 0.587, 0.114],
            Self::Bt709 => [0.2126, 0.7152, 0.0722],
            Self::Bt2020 => [0.2627, 0.6780, 0.0593],
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Bt601 => "bt.601",
            Self::Bt709 => "bt.709",
            Self::Bt2020 => "bt.2020",
        }
    }
}

/// 8-bit YCbCr quantization range.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ColorRange {
    /// Studio / TV limited range (Y: 16..235, Cb/Cr: 16..240).
    #[default]
    Limited,
    /// PC / JPEG full range (Y: 0..255, Cb/Cr: 0..255 centered at 128).
    Full,
}

impl ColorRange {
    pub const fn shader_id(self) -> u32 {
        match self {
            Self::Limited => 0,
            Self::Full => 1,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Limited => "limited",
            Self::Full => "full",
        }
    }
}

/// Real-time Video EQ parameters. Neutral settings (`brightness=0`,
/// `contrast=1`, `saturation=1`, `gamma=1`) bypass the EQ stage completely.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoEq {
    /// Additive RGB brightness offset in `[-1.0, 1.0]` (default `0.0`).
    pub brightness: f32,
    /// Contrast multiplier pivoted around `0.5`, in `[0.0, 3.0]` (default `1.0`).
    pub contrast: f32,
    /// Chroma saturation multiplier in `[0.0, 3.0]` (default `1.0`, `0.0` = grayscale).
    pub saturation: f32,
    /// Display gamma adjustment in `[0.1, 4.0]` (default `1.0`, applies `pow(c, 1/gamma)`).
    pub gamma: f32,
}

impl Default for VideoEq {
    fn default() -> Self {
        Self::neutral()
    }
}

impl VideoEq {
    pub const fn neutral() -> Self {
        Self {
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            gamma: 1.0,
        }
    }

    /// Clamp parameters to safe finite ranges.
    pub fn clamped(self) -> Self {
        let finite = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };
        Self {
            brightness: finite(self.brightness, 0.0).clamp(-1.0, 1.0),
            contrast: finite(self.contrast, 1.0).clamp(0.0, 3.0),
            saturation: finite(self.saturation, 1.0).clamp(0.0, 3.0),
            gamma: finite(self.gamma, 1.0).clamp(0.1, 4.0),
        }
    }

    /// True when every parameter is at its exact neutral identity value,
    /// enabling a zero-cost bypass in both WGSL and CPU paths.
    pub fn is_neutral(self) -> bool {
        let eq = self.clamped();
        eq.brightness.abs() < 1e-6
            && (eq.contrast - 1.0).abs() < 1e-6
            && (eq.saturation - 1.0).abs() < 1e-6
            && (eq.gamma - 1.0).abs() < 1e-6
    }

    /// Apply Video EQ to an RGB triple in `[0, 1]`, bypassing identically when neutral.
    pub fn apply_rgb(self, rgb: [f32; 3], matrix: ColorMatrix) -> [f32; 3] {
        if self.is_neutral() {
            return rgb;
        }
        let eq = self.clamped();
        let mut out = [
            (rgb[0] - 0.5) * eq.contrast + 0.5 + eq.brightness,
            (rgb[1] - 0.5) * eq.contrast + 0.5 + eq.brightness,
            (rgb[2] - 0.5) * eq.contrast + 0.5 + eq.brightness,
        ];
        let [kr, kg, kb] = matrix.luma_weights();
        let luma = kr * out[0] + kg * out[1] + kb * out[2];
        for c in &mut out {
            *c = (luma + (*c - luma) * eq.saturation).clamp(0.0, 1.0);
        }
        if (eq.gamma - 1.0).abs() >= 1e-6 {
            let inv_gamma = 1.0 / eq.gamma;
            for c in &mut out {
                *c = c.max(0.0).powf(inv_gamma);
            }
        }
        out
    }
}

/// Lightweight 4-tap rotated-grid debanding parameters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DebandConfig {
    pub enabled: bool,
    /// Maximum per-channel normalized delta (`[0.001, 0.25]`) eligible for smoothing.
    pub threshold: f32,
    /// Sampling radius in source texels (`[1.0, 16.0]`).
    pub radius: f32,
}

impl Default for DebandConfig {
    fn default() -> Self {
        Self::disabled()
    }
}

impl DebandConfig {
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            threshold: 0.02,
            radius: 4.0,
        }
    }

    pub const fn subtle() -> Self {
        Self {
            enabled: true,
            threshold: 0.025,
            radius: 4.0,
        }
    }

    pub fn clamped(self) -> Self {
        let finite = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };
        Self {
            enabled: self.enabled,
            threshold: finite(self.threshold, 0.02).clamp(0.001, 0.25),
            radius: finite(self.radius, 4.0).clamp(1.0, 16.0),
        }
    }
}

/// Dithering mode applied prior to 8-bit quantization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DitherMode {
    /// No dithering (pure rounding).
    None,
    /// Deterministic 4x4 Bayer ordered dithering (`[-0.5, +0.5] / 255`).
    OrderedBayer4x4,
    /// Triangular PDF interleaved gradient noise (`[-1.0, +1.0] / 255`).
    #[default]
    Triangular,
}

impl DitherMode {
    pub const fn shader_id(self) -> u32 {
        match self {
            Self::None => 0,
            Self::OrderedBayer4x4 => 1,
            Self::Triangular => 2,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::OrderedBayer4x4 => "ordered-bayer-4x4",
            Self::Triangular => "triangular",
        }
    }
}

/// High-level HDR presentation state reported in configuration and telemetry.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum HdrMode {
    /// Standard Dynamic Range content and output.
    #[default]
    Sdr,
    /// HDR content tone-mapped to SDR target peak luminance (in cd/m2).
    ToneMapped { peak_nits: f32 },
    /// Native HDR10 (ST.2084 PQ / BT.2020) passthrough to HDR swapchain.
    Hdr10Passthrough,
}

impl HdrMode {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Sdr => "sdr",
            Self::ToneMapped { .. } => "hdr-tonemapped",
            Self::Hdr10Passthrough => "hdr10-passthrough",
        }
    }
}

/// Complete video quality configuration for multi-renderer backends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QualityConfig {
    pub scaler: ScalerKind,
    pub color_matrix: ColorMatrix,
    pub color_range: ColorRange,
    pub video_eq: VideoEq,
    pub deband: DebandConfig,
    pub dither: DitherMode,
    pub hdr_mode: HdrMode,
}

impl Default for QualityConfig {
    fn default() -> Self {
        Self::high_quality()
    }
}

impl QualityConfig {
    /// Reference quality preset: Spline36 scaling, BT.709 limited, neutral EQ,
    /// triangular dithering.
    pub const fn high_quality() -> Self {
        Self {
            scaler: ScalerKind::Spline36,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Limited,
            video_eq: VideoEq::neutral(),
            deband: DebandConfig::disabled(),
            dither: DitherMode::Triangular,
            hdr_mode: HdrMode::Sdr,
        }
    }

    /// Minimal-overhead preset for maximum battery / FPS.
    pub const fn fast() -> Self {
        Self {
            scaler: ScalerKind::Bilinear,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Limited,
            video_eq: VideoEq::neutral(),
            deband: DebandConfig::disabled(),
            dither: DitherMode::None,
            hdr_mode: HdrMode::Sdr,
        }
    }
}

/// Convert normalized 8-bit YCbCr (`[0, 1]`) to gamma-encoded RGB (`[0, 1]`)
/// using the exact matrix and quantization range used by `video_hq.wgsl`.
pub fn yuv_to_rgb(y: f32, u: f32, v: f32, matrix: ColorMatrix, range: ColorRange) -> [f32; 3] {
    let (luma, cb, cr) = match range {
        ColorRange::Limited => (
            (y - 16.0 / 255.0) * (255.0 / 219.0),
            (u - 128.0 / 255.0) * (255.0 / 224.0),
            (v - 128.0 / 255.0) * (255.0 / 224.0),
        ),
        ColorRange::Full => (y, u - 128.0 / 255.0, v - 128.0 / 255.0),
    };
    let (r, g, b) = match matrix {
        ColorMatrix::Bt601 => (
            luma + 1.402 * cr,
            luma - 0.344_136 * cb - 0.714_136 * cr,
            luma + 1.772 * cb,
        ),
        ColorMatrix::Bt709 => (
            luma + 1.5748 * cr,
            luma - 0.187_324 * cb - 0.468_124 * cr,
            luma + 1.8556 * cb,
        ),
        ColorMatrix::Bt2020 => (
            luma + 1.4746 * cr,
            luma - 0.164_553 * cb - 0.571_353 * cr,
            luma + 1.8814 * cb,
        ),
    };
    [r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)]
}

/// Encode 8-bit RGB to 8-bit YCbCr for any `(ColorMatrix, ColorRange)` pair
/// (inverse of [`yuv_to_rgb`]).
pub fn rgb_to_yuv(rgb: [u8; 3], matrix: ColorMatrix, range: ColorRange) -> [u8; 3] {
    let r = f64::from(rgb[0]) / 255.0;
    let g = f64::from(rgb[1]) / 255.0;
    let b = f64::from(rgb[2]) / 255.0;
    let [kr, kg, kb] = matrix.luma_weights();
    let (kr, kg, kb) = (f64::from(kr), f64::from(kg), f64::from(kb));
    let luma = kr * r + kg * g + kb * b;
    let cb = (b - luma) / (2.0 * (1.0 - kb));
    let cr = (r - luma) / (2.0 * (1.0 - kr));
    match range {
        ColorRange::Limited => [
            (16.0 + 219.0 * luma).round().clamp(0.0, 255.0) as u8,
            (128.0 + 224.0 * cb).round().clamp(0.0, 255.0) as u8,
            (128.0 + 224.0 * cr).round().clamp(0.0, 255.0) as u8,
        ],
        ColorRange::Full => [
            (255.0 * luma).round().clamp(0.0, 255.0) as u8,
            (128.0 + 255.0 * cb).round().clamp(0.0, 255.0) as u8,
            (128.0 + 255.0 * cr).round().clamp(0.0, 255.0) as u8,
        ],
    }
}

/// Catmull-Rom cubic kernel (`B=0, C=0.5`), support `|x| < 2`.
pub fn catmull_rom_weight(x: f32) -> f32 {
    let ax = x.abs();
    if ax < 1.0 {
        (1.5 * ax - 2.5) * ax * ax + 1.0
    } else if ax < 2.0 {
        ((-0.5 * ax + 2.5) * ax - 4.0) * ax + 2.0
    } else {
        0.0
    }
}

/// Windowed sinc Lanczos3 kernel, support `|x| < 3`.
pub fn lanczos3_weight(x: f32) -> f32 {
    let ax = x.abs();
    if ax < 1e-5 {
        return 1.0;
    }
    if ax >= 3.0 {
        return 0.0;
    }
    let pix = PI * ax;
    let pix3 = pix / 3.0;
    (pix.sin() / pix) * (pix3.sin() / pix3)
}

/// AviSynth / MPV Spline36 piecewise cubic kernel, support `|x| < 3`.
pub fn spline36_weight(x: f32) -> f32 {
    let ax = x.abs();
    if ax < 1.0 {
        ((13.0 / 11.0 * ax - 453.0 / 209.0) * ax - 3.0 / 209.0) * ax + 1.0
    } else if ax < 2.0 {
        let t = ax - 1.0;
        ((-6.0 / 11.0 * t + 270.0 / 209.0) * t - 156.0 / 209.0) * t
    } else if ax < 3.0 {
        let t = ax - 2.0;
        ((1.0 / 11.0 * t - 45.0 / 209.0) * t + 26.0 / 209.0) * t
    } else {
        0.0
    }
}

/// Normalized 4x4 Bayer ordered dither offset in `[-0.5, +0.5)`.
pub fn bayer_4x4(x: u32, y: u32) -> f32 {
    const TABLE: [f32; 16] = [
        0.0, 8.0, 2.0, 10.0, 12.0, 4.0, 14.0, 6.0, 3.0, 11.0, 1.0, 9.0, 15.0, 7.0, 13.0, 5.0,
    ];
    let idx = (((y & 3) << 2) | (x & 3)) as usize;
    (TABLE[idx] + 0.5) / 16.0 - 0.5
}

/// Interleaved gradient noise in `[0, 1)`.
fn ign(x: f32, y: f32) -> f32 {
    let v = (52.982_918 * ((0.067_110_56 * x + 0.005_837_15 * y).fract())).fract();
    if v < 0.0 {
        v + 1.0
    } else {
        v
    }
}

/// Triangular PDF dither offset in `[-1.0, +1.0]`, matching `video_hq.wgsl`.
pub fn triangular_noise(x: u32, y: u32, frame_index: u32) -> f32 {
    let shift = (frame_index & 63) as f32 * 5.588_238;
    let fx = x as f32 + shift;
    let fy = y as f32 + shift * 1.317;
    let n1 = ign(fx, fy);
    let n2 = ign(fx + 17.0, fy + 31.0);
    n1 - n2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernels_satisfy_partition_of_unity_and_interpolation_points() {
        // Every filter must equal 1 at x=0 and 0 at non-zero integer offsets.
        for (name, f, radius) in [
            ("catmull-rom", catmull_rom_weight as fn(f32) -> f32, 2i32),
            ("lanczos3", lanczos3_weight as fn(f32) -> f32, 3i32),
            ("spline36", spline36_weight as fn(f32) -> f32, 3i32),
        ] {
            assert!((f(0.0) - 1.0).abs() < 1e-5, "{name}(0) != 1");
            for k in 1..=radius {
                assert!(
                    f(k as f32).abs() < 1e-5,
                    "{name}({k}) = {}, expected 0",
                    f(k as f32)
                );
            }
            // Sum of integer-shifted weights at fractional phase must be ~1.0.
            for step in 0..=10 {
                let phase = step as f32 / 10.0;
                let sum: f32 = (-radius + 1..=radius).map(|k| f(k as f32 - phase)).sum();
                let tol = if name == "lanczos3" { 0.03 } else { 1e-4 };
                assert!(
                    (sum - 1.0).abs() < tol,
                    "{name} weight sum at phase {phase}: {sum}"
                );
            }
        }
    }

    #[test]
    fn color_matrices_and_ranges_roundtrip_primaries() {
        for matrix in [ColorMatrix::Bt601, ColorMatrix::Bt709, ColorMatrix::Bt2020] {
            for range in [ColorRange::Limited, ColorRange::Full] {
                for rgb in [
                    [0, 0, 0],
                    [255, 255, 255],
                    [255, 0, 0],
                    [0, 255, 0],
                    [0, 0, 255],
                    [180, 120, 60],
                ] {
                    let yuv = rgb_to_yuv(rgb, matrix, range);
                    let decoded = yuv_to_rgb(
                        f32::from(yuv[0]) / 255.0,
                        f32::from(yuv[1]) / 255.0,
                        f32::from(yuv[2]) / 255.0,
                        matrix,
                        range,
                    );
                    for ch in 0..3 {
                        let got = (decoded[ch] * 255.0).round() as u8;
                        assert!(
                            got.abs_diff(rgb[ch]) <= 3,
                            "{matrix:?}/{range:?} rgb {rgb:?} ch {ch}: got {got}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn video_eq_neutral_is_exact_bypass_and_controls_behave() {
        let neutral = VideoEq::neutral();
        assert!(neutral.is_neutral());
        let sample = [0.234_567, 0.567_891, 0.891_234];
        assert_eq!(neutral.apply_rgb(sample, ColorMatrix::Bt709), sample);

        // Zero saturation collapses to luma grey.
        let gray_eq = VideoEq {
            saturation: 0.0,
            ..VideoEq::neutral()
        };
        assert!(!gray_eq.is_neutral());
        let gray = gray_eq.apply_rgb([1.0, 0.0, 0.0], ColorMatrix::Bt709);
        assert!((gray[0] - 0.2126).abs() < 1e-4);
        assert!((gray[0] - gray[1]).abs() < 1e-6);
        assert!((gray[1] - gray[2]).abs() < 1e-6);

        // Brightness +0.2 lifts mid-grey by +0.2.
        let bright = VideoEq {
            brightness: 0.2,
            ..VideoEq::neutral()
        };
        let lifted = bright.apply_rgb([0.5, 0.5, 0.5], ColorMatrix::Bt709);
        assert!((lifted[0] - 0.7).abs() < 1e-5);

        // Gamma > 1 brightens midtones: 0.5^(1/2) = ~0.7071.
        let gamma = VideoEq {
            gamma: 2.0,
            ..VideoEq::neutral()
        };
        let lifted = gamma.apply_rgb([0.5, 0.5, 0.5], ColorMatrix::Bt709);
        assert!((lifted[0] - 0.5f32.sqrt()).abs() < 1e-5);
    }

    #[test]
    fn dither_generators_stay_within_bounds_and_zero_mean() {
        let mut bayer_sum = 0.0f32;
        for y in 0..4 {
            for x in 0..4 {
                let d = bayer_4x4(x, y);
                assert!((-0.5..=0.5).contains(&d), "bayer out of range: {d}");
                bayer_sum += d;
            }
        }
        assert!(bayer_sum.abs() < 1e-5, "bayer 4x4 must have zero mean");

        let mut tri_sum = 0.0f32;
        let count = 32 * 32;
        for y in 0..32 {
            for x in 0..32 {
                let t = triangular_noise(x, y, 7);
                assert!(
                    (-1.0..=1.0).contains(&t),
                    "triangular noise out of range: {t}"
                );
                tri_sum += t;
            }
        }
        assert!(
            (tri_sum / count as f32).abs() < 0.1,
            "triangular noise mean drifted: {}",
            tri_sum / count as f32
        );
    }
}

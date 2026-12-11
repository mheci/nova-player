#![forbid(unsafe_code)]
//! Headless HDR/10-bit GPU renderer.
//!
//! Uploads 10-bit P010 or yuv420p10le YCbCr planes as integer textures and
//! renders BT.2020 PQ/HLG (or SDR BT.709/BT.2020) to either:
//! - a tone-mapped, sRGB-encoded `Rgba8Unorm` SDR texture (with selectable
//!   [`ToneMapAlgorithm`]: BT.2390, Hable, Reinhard, Clip, or legacy exponential
//!   shoulder), or
//! - an ST.2084 PQ / BT.2020 `Rgb10a2Unorm` passthrough texture paired with
//!   [`Hdr10Metadata`] ready for a DXGI 1.6 HDR10 swapchain.
//!
//! Color conversion and tone mapping run in WGSL; the Rust side only validates
//! strides and schedules the uploads.
//!
//! There is no window, surface or display handle. After [`HdrRenderer::render`]
//! or [`HdrRenderer::render_with_options`] returns, the caller owns a texture
//! it can bind or blit; the player path never reads pixels back to the CPU.
//! Row 0 of every input plane and of the output texture is the top row.
//!
//! Colorimetry (checked 2026-12-03):
//! - PQ constants: SMPTE ST 2084:2014 / ITU-R BT.2100.
//! - HLG OETF inverse, OOTF and BT.2020 luminance weights: ITU-R BT.2100.
//! - BT.2390 EETF Hermite spline: ITU-R BT.2390-10.
//! - BT.2020 -> BT.709 primaries matrix: ITU-R BT.2407-0 section 2.2.
//! - BT.709 -> BT.2020 primaries matrix: ITU-R BT.2087-0.
//! - P010 packing: 10 bits in the high bits, low 6 zero (Microsoft P010 /
//!   FFmpeg `AV_PIX_FMT_P010LE`); yuv420p10le uses the low 10 bits.

use std::cell::RefCell;

/// Cap input at 16 M luma samples so bad callers cannot drive an unbounded
/// texture or target allocation. 4K (8.3 M) fits; 8K does not.
const MAX_PIXELS: u32 = 16 * 1024 * 1024;

/// Errors from device creation or frame validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HdrError {
    /// No GPU adapter was available for a headless device.
    NoAdapter,
    /// Dimensions, strides or plane lengths are invalid.
    InvalidFrame(String),
    /// A wgpu call failed in a way without a dedicated variant.
    Gpu(String),
}

impl std::fmt::Display for HdrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoAdapter => write!(f, "no GPU adapter is available"),
            Self::InvalidFrame(message) => write!(f, "invalid HDR frame: {message}"),
            Self::Gpu(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for HdrError {}

impl From<wgpu::RequestDeviceError> for HdrError {
    fn from(value: wgpu::RequestDeviceError) -> Self {
        Self::Gpu(value.to_string())
    }
}

/// Transfer function carried by the YCbCr samples.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Transfer {
    /// SDR, BT.709 OETF (also used by BT.2020 SDR).
    #[default]
    Sdr,
    /// SMPTE ST 2084 / BT.2100 PQ.
    Pq,
    /// BT.2100 HLG at the 1000 cd/m2 nominal peak.
    Hlg,
}

/// YCbCr matrix / source primaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Matrix {
    #[default]
    Bt709,
    Bt2020,
}

/// 10-bit YCbCr quantization range.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HdrColorRange {
    /// Limited/studio range: Y 64..940, Cb/Cr 64..960 centered at 512.
    #[default]
    Limited,
    /// Full/PC range: Y 0..1023, Cb/Cr 0..1023 centered at 512.
    Full,
}

/// Selectable HDR-to-SDR tone-mapping algorithm.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToneMapAlgorithm {
    /// ITU-R BT.2390 EETF Hermite spline in PQ space.
    #[default]
    Bt2390,
    /// John Hable / Uncharted 2 filmic tone-mapping curve.
    Hable,
    /// Extended Reinhard luminance tone-mapping with white point.
    Reinhard,
    /// Linear scale + hard clip at target peak luminance.
    Clip,
    /// Reference-white-anchored exponential shoulder (`1 - exp(-8 * nits / 1000)`),
    /// preserved for backwards compatibility with [`HdrRenderer::render`].
    ExponentialShoulder,
}

impl ToneMapAlgorithm {
    fn shader_id(self) -> u32 {
        match self {
            Self::ExponentialShoulder => 0,
            Self::Bt2390 => 1,
            Self::Hable => 2,
            Self::Reinhard => 3,
            Self::Clip => 4,
        }
    }
}

/// SMPTE ST 2086 mastering display + CTA-861.3 content light level metadata,
/// using the exact unit conventions of `DXGI_HDR_METADATA_HDR10` so a DXGI 1.6
/// swapchain (`IDXGISwapChain4::SetHDRMetaData`) can consume it directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hdr10Metadata {
    /// Red primary CIE 1931 (x, y) scaled by 50_000 (0.00002 increments).
    pub red_primary: [u16; 2],
    /// Green primary CIE 1931 (x, y) scaled by 50_000 (0.00002 increments).
    pub green_primary: [u16; 2],
    /// Blue primary CIE 1931 (x, y) scaled by 50_000 (0.00002 increments).
    pub blue_primary: [u16; 2],
    /// White point CIE 1931 (x, y) scaled by 50_000 (0.00002 increments).
    pub white_point: [u16; 2],
    /// Maximum mastering display luminance in 1 cd/m2 (nit) increments.
    pub max_mastering_luminance: u32,
    /// Minimum mastering display luminance in 0.0001 cd/m2 increments (e.g. 50 = 0.005 nits).
    pub min_mastering_luminance: u32,
    /// Maximum Content Light Level (MaxCLL) in cd/m2.
    pub max_content_light_level: u16,
    /// Maximum Frame-Average Light Level (MaxFALL) in cd/m2.
    pub max_frame_average_light_level: u16,
}

impl Hdr10Metadata {
    /// Standard BT.2020 primaries with D65 white point.
    pub const fn bt2020_d65(
        max_mastering_nits: u32,
        min_mastering_ten_thousandths_nits: u32,
        max_cll: u16,
        max_fall: u16,
    ) -> Self {
        Self {
            red_primary: [35_400, 14_600],  // (0.708, 0.292)
            green_primary: [8_500, 39_850], // (0.170, 0.797)
            blue_primary: [6_550, 2_300],   // (0.131, 0.046)
            white_point: [15_635, 16_450],  // D65 (0.3127, 0.3290)
            max_mastering_luminance: max_mastering_nits,
            min_mastering_luminance: min_mastering_ten_thousandths_nits,
            max_content_light_level: max_cll,
            max_frame_average_light_level: max_fall,
        }
    }

    /// Standard Display-P3 primaries with D65 white point (common in HDR10 masters).
    pub const fn display_p3_d65(
        max_mastering_nits: u32,
        min_mastering_ten_thousandths_nits: u32,
        max_cll: u16,
        max_fall: u16,
    ) -> Self {
        Self {
            red_primary: [34_000, 16_000],   // (0.680, 0.320)
            green_primary: [13_250, 34_500], // (0.265, 0.690)
            blue_primary: [7_500, 3_000],    // (0.150, 0.060)
            white_point: [15_635, 16_450],   // D65 (0.3127, 0.3290)
            max_mastering_luminance: max_mastering_nits,
            min_mastering_luminance: min_mastering_ten_thousandths_nits,
            max_content_light_level: max_cll,
            max_frame_average_light_level: max_fall,
        }
    }

    /// Best source peak luminance estimate in cd/m2 (MaxCLL if non-zero, else
    /// mastering peak, falling back to 1000 cd/m2).
    pub fn effective_peak_nits(&self) -> f32 {
        if self.max_content_light_level > 0 {
            f32::from(self.max_content_light_level)
        } else if self.max_mastering_luminance > 0 {
            self.max_mastering_luminance as f32
        } else {
            1000.0
        }
    }

    /// Minimum mastering luminance in cd/m2.
    pub fn min_mastering_nits(&self) -> f32 {
        self.min_mastering_luminance as f32 / 10_000.0
    }
}

impl Default for Hdr10Metadata {
    fn default() -> Self {
        Self::bt2020_d65(1000, 50, 1000, 400)
    }
}

/// Output color space and target format mode for [`HdrRenderer`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HdrOutputMode {
    /// Tone-map HDR to SDR BT.709 / sRGB (`Rgba8Unorm`).
    #[default]
    SdrToneMapped,
    /// Passthrough ST.2084 PQ / BT.2020 (`Rgb10a2Unorm`) with SMPTE ST 2086
    /// metadata ready for a DXGI 1.6 HDR10 swapchain
    /// (`DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`).
    Hdr10Passthrough(Hdr10Metadata),
}

impl HdrOutputMode {
    /// Output `wgpu::TextureFormat` produced for this mode.
    pub const fn target_format(self) -> wgpu::TextureFormat {
        match self {
            Self::SdrToneMapped => wgpu::TextureFormat::Rgba8Unorm,
            Self::Hdr10Passthrough(_) => wgpu::TextureFormat::Rgb10a2Unorm,
        }
    }

    /// Mastering metadata if HDR10 passthrough is active.
    pub const fn metadata(self) -> Option<Hdr10Metadata> {
        match self {
            Self::SdrToneMapped => None,
            Self::Hdr10Passthrough(meta) => Some(meta),
        }
    }

    const fn pipeline_variant(self) -> usize {
        match self {
            Self::SdrToneMapped => 0,
            Self::Hdr10Passthrough(_) => 1,
        }
    }

    /// True when native HDR10 ST.2084 passthrough is active.
    pub const fn is_hdr10_passthrough(self) -> bool {
        matches!(self, Self::Hdr10Passthrough(_))
    }

    /// Choose an [`HdrOutputMode`] from display HDR state and content metadata.
    pub fn select_for_display(
        display_hdr_active: bool,
        content_is_hdr: bool,
        metadata: Option<Hdr10Metadata>,
    ) -> Self {
        if display_hdr_active && content_is_hdr {
            Self::Hdr10Passthrough(metadata.unwrap_or_default())
        } else {
            Self::SdrToneMapped
        }
    }
}

/// Display luminance and Windows 11 SDR content white-level calibration helper.
///
/// Bridges `DisplayTimingInfo` (`sdr_white_level_nits`, `max_luminance_nits`,
/// `min_luminance_nits`) into [`HdrRenderOptions`] and SDR-on-HDR canvas gain
/// factors so SDR video, OSDs, and subtitles match the Windows HDR SDR content
/// brightness slider cleanly.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SdrWhiteCalibration {
    /// Target diffuse SDR white level in cd/m2 (Windows slider: `80..=480`,
    /// ITU-R BT.2408 reference: `203.0`).
    pub sdr_white_level_nits: f32,
    /// Display peak luminance in cd/m2.
    pub display_max_luminance_nits: f32,
    /// Display minimum black level in cd/m2.
    pub display_min_luminance_nits: f32,
}

impl Default for SdrWhiteCalibration {
    fn default() -> Self {
        Self::bt2408_reference()
    }
}

impl SdrWhiteCalibration {
    /// ITU-R BT.2408 reference SDR diffuse white (`203` nits) on a standard display.
    pub const fn bt2408_reference() -> Self {
        Self {
            sdr_white_level_nits: 203.0,
            display_max_luminance_nits: 250.0,
            display_min_luminance_nits: 0.05,
        }
    }

    /// Windows 11 baseline SDR white (`80` nits, corresponding to `SDRWhiteLevel == 1000`).
    pub const fn windows_baseline() -> Self {
        Self {
            sdr_white_level_nits: 80.0,
            display_max_luminance_nits: 250.0,
            display_min_luminance_nits: 0.05,
        }
    }

    /// Construct from explicit display luminance measurements (clamped to safe
    /// finite ranges).
    pub fn new(sdr_white_nits: f32, max_luminance_nits: f32, min_luminance_nits: f32) -> Self {
        let sdr = if sdr_white_nits.is_finite() {
            sdr_white_nits.clamp(80.0, 480.0)
        } else {
            203.0
        };
        let max_lum = if max_luminance_nits.is_finite() && max_luminance_nits > 0.0 {
            max_luminance_nits.clamp(80.0, 10_000.0)
        } else {
            sdr.max(250.0)
        };
        let min_lum = if min_luminance_nits.is_finite() && min_luminance_nits >= 0.0 {
            min_luminance_nits.clamp(0.0, 10.0)
        } else {
            0.05
        };
        Self {
            sdr_white_level_nits: sdr,
            display_max_luminance_nits: max_lum,
            display_min_luminance_nits: min_lum,
        }
    }

    /// Convert Windows `DISPLAYCONFIG_SDR_WHITE_LEVEL.SDRWhiteLevel`
    /// (`1000 == 80 nits`, `2500 == 200 nits`, `6000 == 480 nits`) plus
    /// `IDXGIOutput6` max/min luminance into a calibrated struct.
    pub fn from_windows_sdr_white_level(
        raw_sdr_white_level: u32,
        max_luminance_nits: f32,
        min_luminance_nits: f32,
    ) -> Self {
        let sdr_nits = if raw_sdr_white_level == 0 {
            203.0
        } else {
            (raw_sdr_white_level as f32 / 1000.0) * 80.0
        };
        Self::new(sdr_nits, max_luminance_nits, min_luminance_nits)
    }

    /// Linear gain multiplier for placing 1.0-white SDR elements onto an 80-nit
    /// reference scRGB HDR canvas (`sdr_white_level_nits / 80.0`).
    pub fn scrgb_sdr_gain(&self) -> f32 {
        self.sdr_white_level_nits.clamp(80.0, 480.0) / 80.0
    }

    /// ST.2084 PQ code value `[0, 1]` corresponding to the calibrated SDR diffuse
    /// white level (for compositing SDR graphics/subtitles into a PQ10 target).
    pub fn sdr_white_pq_signal(&self) -> f32 {
        pq_oetf(self.sdr_white_level_nits.clamp(80.0, 480.0))
    }

    /// Target peak luminance in cd/m2 recommended when tone-mapping HDR content
    /// to SDR on this display.
    pub fn recommended_tone_map_target_nits(&self) -> f32 {
        let base = self
            .display_max_luminance_nits
            .max(self.sdr_white_level_nits);
        base.clamp(80.0, 1000.0)
    }

    /// Select the appropriate [`HdrOutputMode`] for this display and stream.
    pub fn select_output_mode(
        &self,
        display_hdr_active: bool,
        content_is_hdr: bool,
        metadata: Option<Hdr10Metadata>,
    ) -> HdrOutputMode {
        HdrOutputMode::select_for_display(display_hdr_active, content_is_hdr, metadata)
    }
}

/// Options controlling HDR tone-mapping, passthrough output, and peak luminance.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HdrRenderOptions {
    pub tone_map: ToneMapAlgorithm,
    pub output_mode: HdrOutputMode,
    pub range: HdrColorRange,
    /// Source HDR peak luminance in cd/m2 (clamped to `[80.0, 10000.0]`).
    pub source_peak_nits: f32,
    /// Target SDR display peak luminance in cd/m2 (clamped to `[80.0, 1000.0]`).
    pub target_peak_nits: f32,
}

impl Default for HdrRenderOptions {
    fn default() -> Self {
        Self {
            tone_map: ToneMapAlgorithm::Bt2390,
            output_mode: HdrOutputMode::SdrToneMapped,
            range: HdrColorRange::Limited,
            source_peak_nits: 1000.0,
            target_peak_nits: 203.0,
        }
    }
}

impl HdrRenderOptions {
    /// Backwards-compatible options matching the original [`HdrRenderer::render`]
    /// exponential-shoulder SDR tone-mapper.
    pub const fn legacy_sdr() -> Self {
        Self {
            tone_map: ToneMapAlgorithm::ExponentialShoulder,
            output_mode: HdrOutputMode::SdrToneMapped,
            range: HdrColorRange::Limited,
            source_peak_nits: 1000.0,
            target_peak_nits: 203.0,
        }
    }

    /// Convenience constructor for HDR10 ST.2084 / BT.2020 passthrough.
    pub fn hdr10_passthrough(metadata: Hdr10Metadata) -> Self {
        Self {
            tone_map: ToneMapAlgorithm::Bt2390,
            output_mode: HdrOutputMode::Hdr10Passthrough(metadata),
            range: HdrColorRange::Limited,
            source_peak_nits: metadata.effective_peak_nits(),
            target_peak_nits: 203.0,
        }
    }

    /// Build calibrated [`HdrRenderOptions`] from display luminance / Windows 11
    /// SDR white-level calibration, HDR active state, and stream metadata.
    pub fn calibrated_for_display(
        calibration: SdrWhiteCalibration,
        display_hdr_active: bool,
        content_is_hdr: bool,
        metadata: Option<Hdr10Metadata>,
        tone_map: ToneMapAlgorithm,
    ) -> Self {
        let output_mode =
            calibration.select_output_mode(display_hdr_active, content_is_hdr, metadata);
        let source_peak_nits = metadata
            .map(|m| m.effective_peak_nits())
            .unwrap_or(1000.0)
            .clamp(80.0, 10_000.0);
        Self {
            tone_map,
            output_mode,
            range: HdrColorRange::Limited,
            source_peak_nits,
            target_peak_nits: calibration.recommended_tone_map_target_nits(),
        }
    }
}

/// One plane with a byte stride. Data may be padded; only `width * 2` bytes
/// per row (four bytes per chroma pair for P010 UV) are read.
#[derive(Clone, Copy, Debug)]
pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
}

impl<'a> Plane<'a> {
    pub const fn new(data: &'a [u8], stride: usize) -> Self {
        Self { data, stride }
    }
}

/// 10-bit 4:2:0 input layouts accepted by [`HdrRenderer`].
#[derive(Clone, Copy, Debug)]
pub enum Planes<'a> {
    /// Planar yuv420p10le: separate Y, U and V planes, 10 bits in the low bits.
    Planar10 {
        y: Plane<'a>,
        u: Plane<'a>,
        v: Plane<'a>,
    },
    /// Semi-planar P010: Y plane plus interleaved UV, 10 bits in the high bits.
    P010 { y: Plane<'a>, uv: Plane<'a> },
}

impl Planes<'_> {
    fn format(self) -> PixelFormat {
        match self {
            Self::Planar10 { .. } => PixelFormat::Planar10,
            Self::P010 { .. } => PixelFormat::P010,
        }
    }
}

/// One 10-bit 4:2:0 frame, top-down, limited range by default.
#[derive(Clone, Copy, Debug)]
pub struct HdrFrame<'a> {
    pub width: u32,
    pub height: u32,
    pub transfer: Transfer,
    pub matrix: Matrix,
    pub planes: Planes<'a>,
}

/// SMPTE ST 2084 / BT.2100 PQ EOTF (signal `[0, 1]` -> luminance in cd/m2).
pub fn pq_eotf(signal: f32) -> f32 {
    const M1: f32 = 0.159_301_76;
    const M2: f32 = 78.843_75;
    const C1: f32 = 0.835_937_5;
    const C2: f32 = 2413.0 / 4096.0 * 32.0;
    const C3: f32 = 18.687_5;
    let p = signal.clamp(0.0, 1.0).powf(1.0 / M2);
    10_000.0 * ((p - C1).max(0.0) / (C2 - C3 * p)).powf(1.0 / M1)
}

/// SMPTE ST 2084 / BT.2100 PQ OETF (luminance in cd/m2 -> signal `[0, 1]`).
pub fn pq_oetf(nits: f32) -> f32 {
    const M1: f32 = 0.159_301_76;
    const M2: f32 = 78.843_75;
    const C1: f32 = 0.835_937_5;
    const C2: f32 = 2413.0 / 4096.0 * 32.0;
    const C3: f32 = 18.687_5;
    let y = (nits / 10_000.0).clamp(0.0, 1.0).powf(M1);
    ((C1 + C2 * y) / (1.0 + C3 * y)).powf(M2)
}

/// CPU reference implementation of [`ToneMapAlgorithm`] matching `color.wgsl`.
/// Maps linear luminance in cd/m2 to display-referred linear SDR `[0, 1]`.
pub fn tone_map_scalar(
    nits: f32,
    algorithm: ToneMapAlgorithm,
    source_peak_nits: f32,
    target_peak_nits: f32,
) -> f32 {
    let l = nits.max(0.0);
    let dst_peak = target_peak_nits.max(1.0);
    let src_peak = source_peak_nits.max(dst_peak);
    match algorithm {
        ToneMapAlgorithm::ExponentialShoulder => 1.0 - (-8.0 * l / 1000.0).exp(),
        ToneMapAlgorithm::Bt2390 => {
            if src_peak <= dst_peak + 1e-3 {
                return (l / dst_peak).clamp(0.0, 1.0);
            }
            let max_lum = pq_oetf(src_peak);
            let target_lum = pq_oetf(dst_peak);
            let e1 = (pq_oetf(l) / max_lum.max(1e-6)).clamp(0.0, 1.0);
            let max_e2 = target_lum / max_lum.max(1e-6);
            let ks = (1.5 * max_e2 - 0.5).max(0.0);
            let e2 = if e1 < ks {
                e1
            } else {
                let t = (e1 - ks) / (1.0 - ks).max(1e-6);
                let t2 = t * t;
                let t3 = t2 * t;
                (2.0 * t3 - 3.0 * t2 + 1.0) * ks
                    + (t3 - 2.0 * t2 + t) * (1.0 - ks)
                    + (-2.0 * t3 + 3.0 * t2) * max_e2
            };
            (pq_eotf(e2 * max_lum) / dst_peak).clamp(0.0, 1.0)
        }
        ToneMapAlgorithm::Hable => {
            fn partial(x: f32) -> f32 {
                const A: f32 = 0.15;
                const B: f32 = 0.50;
                const C: f32 = 0.10;
                const D: f32 = 0.20;
                const E: f32 = 0.02;
                const F: f32 = 0.30;
                ((x * (A * x + C * B) + D * E) / (x * (A * x + B) + D * F)) - E / F
            }
            let x = l / dst_peak;
            let w = (src_peak / dst_peak).max(1.0);
            (partial(x) / partial(w).max(1e-6)).clamp(0.0, 1.0)
        }
        ToneMapAlgorithm::Reinhard => {
            let x = l / dst_peak;
            let w = (src_peak / dst_peak).max(1.0);
            (x * (1.0 + x / (w * w)) / (1.0 + x)).clamp(0.0, 1.0)
        }
        ToneMapAlgorithm::Clip => (l / dst_peak).clamp(0.0, 1.0),
    }
}

/// Linear BT.2020 -> BT.709 primaries (ITU-R BT.2407-0).
pub fn bt2020_to_bt709(rgb: [f32; 3]) -> [f32; 3] {
    [
        1.6605 * rgb[0] - 0.5876 * rgb[1] - 0.0728 * rgb[2],
        -0.1246 * rgb[0] + 1.1329 * rgb[1] - 0.0083 * rgb[2],
        -0.0182 * rgb[0] - 0.1006 * rgb[1] + 1.1187 * rgb[2],
    ]
}

/// Linear BT.709 -> BT.2020 primaries (ITU-R BT.2087-0).
pub fn bt709_to_bt2020(rgb: [f32; 3]) -> [f32; 3] {
    [
        0.627_404 * rgb[0] + 0.329_283 * rgb[1] + 0.043_313 * rgb[2],
        0.069_097 * rgb[0] + 0.919_540 * rgb[1] + 0.011_362 * rgb[2],
        0.016_391 * rgb[0] + 0.088_013 * rgb[1] + 0.895_595 * rgb[2],
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PixelFormat {
    Planar10,
    P010,
}

impl PixelFormat {
    fn index(self) -> usize {
        match self {
            Self::Planar10 => 0,
            Self::P010 => 1,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Config {
    transfer: u32,
    matrix: u32,
    tone_map: u32,
    output_mode: u32,
    source_peak_nits: f32,
    target_peak_nits: f32,
    range: u32,
    _pad: u32,
}

/// A wgpu device/queue pair with both 10-bit input pipelines (SDR `Rgba8Unorm`
/// and HDR10 passthrough `Rgb10a2Unorm`).
pub struct HdrRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    /// `[output_variant][pixel_format]`: 0 = SDR Rgba8Unorm, 1 = HDR10 Rgb10a2Unorm.
    pipelines: [[wgpu::RenderPipeline; 2]; 2],
    layouts: [wgpu::BindGroupLayout; 2],
    uniform: wgpu::Buffer,
    cache: RefCell<Option<CachedFrame>>,
}

struct CachedFrame {
    width: u32,
    height: u32,
    format: PixelFormat,
    target_format: wgpu::TextureFormat,
    planes: Vec<wgpu::Texture>,
    bind_group: wgpu::BindGroup,
    target: wgpu::Texture,
    target_view: wgpu::TextureView,
}

impl HdrRenderer {
    /// Create a headless device from the default adapter.
    pub fn new() -> Result<Self, HdrError> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        }))
        .map_err(|_| HdrError::NoAdapter)?;
        Self::new_with_adapter(adapter)
    }

    /// Create a headless device from an adapter the caller already selected.
    pub fn new_with_adapter(adapter: wgpu::Adapter) -> Result<Self, HdrError> {
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("nova-hdr"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                ..Default::default()
            }))?;

        let bounds = [
            (PixelFormat::Planar10, "hdr-planar-layout"),
            (PixelFormat::P010, "hdr-p010-layout"),
        ];
        let layouts = bounds.map(|(format, label)| build_layout(&device, format, label));
        let sources = [
            (
                concat!(include_str!("color.wgsl"), include_str!("planar.wgsl")),
                "hdr-planar",
            ),
            (
                concat!(include_str!("color.wgsl"), include_str!("p010.wgsl")),
                "hdr-p010",
            ),
        ];
        let sdr_pipelines = std::array::from_fn(|index| {
            let (source, base_label) = sources[index];
            let label = format!("{base_label}-sdr-pipeline");
            build_pipeline(
                &device,
                &layouts[index],
                source,
                wgpu::TextureFormat::Rgba8Unorm,
                &label,
            )
        });
        let hdr10_pipelines = std::array::from_fn(|index| {
            let (source, base_label) = sources[index];
            let label = format!("{base_label}-hdr10-pipeline");
            build_pipeline(
                &device,
                &layouts[index],
                source,
                wgpu::TextureFormat::Rgb10a2Unorm,
                &label,
            )
        });

        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("hdr-config"),
            size: std::mem::size_of::<Config>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Ok(Self {
            device,
            queue,
            pipelines: [sdr_pipelines, hdr10_pipelines],
            layouts,
            uniform,
            cache: RefCell::new(None),
        })
    }

    /// Render one frame into the cached `Rgba8Unorm` target using the
    /// backwards-compatible SDR exponential-shoulder curve.
    ///
    /// For selectable tone-mapping algorithms (`Bt2390`, `Hable`, `Reinhard`,
    /// `Clip`) or HDR10 passthrough (`Rgb10a2Unorm`), use
    /// [`Self::render_with_options`].
    pub fn render(&self, frame: &HdrFrame<'_>) -> Result<wgpu::Texture, HdrError> {
        self.render_with_options(frame, &HdrRenderOptions::legacy_sdr())
    }

    /// Render one frame using explicit [`HdrRenderOptions`] (tone-mapping
    /// algorithm, SDR vs HDR10 passthrough output mode, and peak luminance).
    ///
    /// The returned texture is `Rgba8Unorm` for [`HdrOutputMode::SdrToneMapped`]
    /// and `Rgb10a2Unorm` (ST.2084 PQ / BT.2020) for
    /// [`HdrOutputMode::Hdr10Passthrough`]. No CPU readback happens on this path.
    pub fn render_with_options(
        &self,
        frame: &HdrFrame<'_>,
        options: &HdrRenderOptions,
    ) -> Result<wgpu::Texture, HdrError> {
        self.validate(frame)?;
        let target_format = options.output_mode.target_format();
        self.ensure_frame(frame, target_format);

        let source_peak_nits = if options.source_peak_nits.is_finite() {
            options.source_peak_nits.clamp(80.0, 10_000.0)
        } else {
            1000.0
        };
        let target_peak_nits = if options.target_peak_nits.is_finite() {
            options.target_peak_nits.clamp(80.0, 1000.0)
        } else {
            203.0
        };

        let config = Config {
            transfer: match frame.transfer {
                Transfer::Sdr => 0,
                Transfer::Pq => 1,
                Transfer::Hlg => 2,
            },
            matrix: match frame.matrix {
                Matrix::Bt709 => 0,
                Matrix::Bt2020 => 1,
            },
            tone_map: options.tone_map.shader_id(),
            output_mode: options.output_mode.pipeline_variant() as u32,
            source_peak_nits,
            target_peak_nits,
            range: match options.range {
                HdrColorRange::Limited => 0,
                HdrColorRange::Full => 1,
            },
            _pad: 0,
        };
        self.queue
            .write_buffer(&self.uniform, 0, bytemuck::bytes_of(&config));

        let mut cache = self.cache.borrow_mut();
        let cached = cache
            .as_mut()
            .ok_or_else(|| HdrError::Gpu("frame cache missing".into()))?;

        let chroma_width = frame.width.div_ceil(2);
        let chroma_height = frame.height.div_ceil(2);
        match &frame.planes {
            Planes::Planar10 { y, u, v } => {
                upload_plane(&self.queue, &cached.planes[0], y, frame.width, frame.height);
                upload_plane(
                    &self.queue,
                    &cached.planes[1],
                    u,
                    chroma_width,
                    chroma_height,
                );
                upload_plane(
                    &self.queue,
                    &cached.planes[2],
                    v,
                    chroma_width,
                    chroma_height,
                );
            }
            Planes::P010 { y, uv } => {
                upload_plane(&self.queue, &cached.planes[0], y, frame.width, frame.height);
                upload_plane(
                    &self.queue,
                    &cached.planes[1],
                    uv,
                    chroma_width,
                    chroma_height,
                );
            }
        }

        let view = &cached.target_view;
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("hdr-frame"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("hdr-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let variant = options.output_mode.pipeline_variant();
            pass.set_pipeline(&self.pipelines[variant][cached.format.index()]);
            pass.set_bind_group(0, &cached.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        // No copy_texture_to_buffer or map_async here: the player samples the
        // returned texture directly, and only tests read pixels back.
        self.queue.submit(Some(encoder.finish()));
        Ok(cached.target.clone())
    }

    /// Return the mastering metadata associated with `options` when HDR10
    /// passthrough is active (ready for DXGI 1.6 `SetHDRMetaData`).
    pub fn output_metadata(&self, options: &HdrRenderOptions) -> Option<Hdr10Metadata> {
        options.output_mode.metadata()
    }

    fn validate(&self, frame: &HdrFrame<'_>) -> Result<(), HdrError> {
        let (width, height) = (frame.width, frame.height);
        if width == 0 || height == 0 {
            return Err(HdrError::InvalidFrame(
                "width and height must be non-zero".into(),
            ));
        }
        let limit = self.device.limits().max_texture_dimension_2d;
        if width > limit
            || height > limit
            || u64::from(width) * u64::from(height) > u64::from(MAX_PIXELS)
        {
            return Err(HdrError::InvalidFrame(
                "dimensions exceed the texture limit or allocation cap".into(),
            ));
        }
        let chroma_width = width.div_ceil(2);
        let chroma_height = height.div_ceil(2);
        match frame.planes {
            Planes::Planar10 { y, u, v } => {
                check_plane("Y", y, width, height, 2)?;
                check_plane("U", u, chroma_width, chroma_height, 2)?;
                check_plane("V", v, chroma_width, chroma_height, 2)?;
            }
            Planes::P010 { y, uv } => {
                check_plane("Y", y, width, height, 2)?;
                check_plane("UV", uv, chroma_width, chroma_height, 4)?;
            }
        }
        Ok(())
    }

    fn ensure_frame(&self, frame: &HdrFrame<'_>, target_format: wgpu::TextureFormat) {
        let format = frame.planes.format();
        let mut cache = self.cache.borrow_mut();
        if cache.as_ref().is_some_and(|cached| {
            cached.width == frame.width
                && cached.height == frame.height
                && cached.format == format
                && cached.target_format == target_format
        }) {
            return;
        }

        let (width, height) = (frame.width, frame.height);
        let chroma_width = width.div_ceil(2);
        let chroma_height = height.div_ceil(2);
        let (planes, uniform_binding_index) = match format {
            PixelFormat::Planar10 => {
                let planes = vec![
                    plane_texture(
                        &self.device,
                        "hdr-y",
                        wgpu::TextureFormat::R16Uint,
                        width,
                        height,
                    ),
                    plane_texture(
                        &self.device,
                        "hdr-u",
                        wgpu::TextureFormat::R16Uint,
                        chroma_width,
                        chroma_height,
                    ),
                    plane_texture(
                        &self.device,
                        "hdr-v",
                        wgpu::TextureFormat::R16Uint,
                        chroma_width,
                        chroma_height,
                    ),
                ];
                (planes, 3)
            }
            PixelFormat::P010 => {
                let planes = vec![
                    plane_texture(
                        &self.device,
                        "hdr-p010-y",
                        wgpu::TextureFormat::R16Uint,
                        width,
                        height,
                    ),
                    plane_texture(
                        &self.device,
                        "hdr-p010-uv",
                        wgpu::TextureFormat::Rg16Uint,
                        chroma_width,
                        chroma_height,
                    ),
                ];
                (planes, 2)
            }
        };
        let views: Vec<_> = planes
            .iter()
            .map(|texture| texture.create_view(&wgpu::TextureViewDescriptor::default()))
            .collect();
        let mut entries: Vec<_> = views
            .iter()
            .enumerate()
            .map(|(index, view)| texture_binding(index as u32, view))
            .collect();
        entries.push(uniform_binding(uniform_binding_index, &self.uniform));
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("hdr-bind-group"),
            layout: &self.layouts[format.index()],
            entries: &entries,
        });
        let target = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("hdr-target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: target_format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
        *cache = Some(CachedFrame {
            width,
            height,
            format,
            target_format,
            planes,
            bind_group,
            target,
            target_view,
        });
    }
}

fn build_layout(device: &wgpu::Device, format: PixelFormat, label: &str) -> wgpu::BindGroupLayout {
    let mut entries = vec![
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Uint,
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 1,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Uint,
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        },
    ];
    let uniform_binding = match format {
        PixelFormat::Planar10 => 3,
        PixelFormat::P010 => 2,
    };
    if format == PixelFormat::Planar10 {
        entries.push(wgpu::BindGroupLayoutEntry {
            binding: 2,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Uint,
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        });
    }
    entries.push(wgpu::BindGroupLayoutEntry {
        binding: uniform_binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    });
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries: &entries,
    })
}

fn build_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    source: &str,
    target_format: wgpu::TextureFormat,
    label: &str,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[Some(layout)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: target_format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

fn plane_texture(
    device: &wgpu::Device,
    label: &'static str,
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn texture_binding<'a>(binding: u32, view: &'a wgpu::TextureView) -> wgpu::BindGroupEntry<'a> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    }
}

fn uniform_binding(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

fn upload_plane(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    plane: &Plane<'_>,
    width: u32,
    height: u32,
) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        plane.data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(plane.stride as u32),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

fn check_plane(
    label: &str,
    plane: Plane<'_>,
    width: u32,
    height: u32,
    bytes_per_texel: u32,
) -> Result<(), HdrError> {
    let row_bytes = (width as usize)
        .checked_mul(bytes_per_texel as usize)
        .ok_or_else(|| HdrError::InvalidFrame(format!("{label} row size overflows usize")))?;
    if plane.stride < row_bytes {
        return Err(HdrError::InvalidFrame(format!(
            "{label} stride {} is smaller than the {row_bytes}-byte row",
            plane.stride
        )));
    }
    if !plane.stride.is_multiple_of(bytes_per_texel as usize) {
        return Err(HdrError::InvalidFrame(format!(
            "{label} stride {} is not a multiple of {bytes_per_texel}",
            plane.stride
        )));
    }
    let needed = plane
        .stride
        .checked_mul(height as usize)
        .ok_or_else(|| HdrError::InvalidFrame(format!("{label} plane size overflows usize")))?;
    if plane.data.len() < needed {
        return Err(HdrError::InvalidFrame(format!(
            "{label} plane needs {needed} bytes, got {}",
            plane.data.len()
        )));
    }
    if u32::try_from(plane.stride).is_err() {
        return Err(HdrError::InvalidFrame(format!(
            "{label} stride exceeds u32"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests;

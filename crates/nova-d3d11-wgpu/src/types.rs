//! Cross-platform pixel format, alignment/crop, colorimetry, and error types
//! for the D3D11 -> wgpu zero-copy video surface bridge.

use std::fmt;

/// Error returned by the D3D11 -> wgpu zero-copy bridge.
#[derive(Debug)]
pub enum BridgeError {
    #[cfg(windows)]
    Win32(windows::core::Error),
    #[cfg(not(windows))]
    Win32(String),
    Unsupported(&'static str),
    InvalidDimensions,
    InvalidInput(&'static str),
    OutOfOrder(&'static str),
    FrameInFlight,
}

#[cfg(windows)]
impl From<windows::core::Error> for BridgeError {
    fn from(error: windows::core::Error) -> Self {
        Self::Win32(error)
    }
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Win32(error) => write!(f, "D3D11/D3D12 call failed: {error}"),
            Self::Unsupported(reason) => write!(f, "unsupported bridge configuration: {reason}"),
            Self::InvalidDimensions => {
                write!(f, "video surface dimensions must be nonzero and valid")
            }
            Self::InvalidInput(reason) => write!(f, "invalid bridge input: {reason}"),
            Self::OutOfOrder(reason) => write!(f, "cross-API ordering violation: {reason}"),
            Self::FrameInFlight => {
                write!(f, "a frame is already sampling the shared video surface")
            }
        }
    }
}

impl std::error::Error for BridgeError {}

/// Semi-planar 4:2:0 video surface pixel format supported by the zero-copy
/// D3D11 -> DX12/wgpu bridge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SurfacePixelFormat {
    /// 8-bit 4:2:0 semi-planar (`DXGI_FORMAT_NV12`: `R8Unorm` Y + `Rg8Unorm` UV).
    Nv12,
    /// 10-bit 4:2:0 semi-planar (`DXGI_FORMAT_P010`: `R16Unorm` Y + `Rg16Unorm` UV,
    /// 10 active bits in the high bits, low 6 bits zero).
    P010,
}

impl SurfacePixelFormat {
    /// Bits per channel (8 for NV12, 10 for P010).
    pub const fn bit_depth(self) -> u8 {
        match self {
            Self::Nv12 => 8,
            Self::P010 => 10,
        }
    }

    /// Bytes per luma sample in memory (1 for NV12, 2 for P010).
    pub const fn bytes_per_luma_sample(self) -> u32 {
        match self {
            Self::Nv12 => 1,
            Self::P010 => 2,
        }
    }

    /// Bytes per interleaved Cb/Cr pair in memory (2 for NV12, 4 for P010).
    pub const fn bytes_per_chroma_pair(self) -> u32 {
        match self {
            Self::Nv12 => 2,
            Self::P010 => 4,
        }
    }

    /// Required coded-width alignment in luma pixels for D3D11/D3D12 shared
    /// plane-view pitch compatibility.
    ///
    /// D3D12 multi-planar plane views require a 64-byte-aligned row pitch,
    /// whereas D3D11 shared allocations may be tightly pitched when the width
    /// is unaligned. Using 64-pixel alignment satisfies 64-byte pitch for NV12
    /// (64 bytes), 128-byte pitch for P010 (128 bytes), H.264 16-pixel
    /// macroblocks, and HEVC 64-pixel CTUs simultaneously.
    pub const fn coded_width_alignment(self) -> u32 {
        match self {
            Self::Nv12 | Self::P010 => 64,
        }
    }

    /// Required coded-height alignment in luma pixels (4:2:0 requires even).
    pub const fn coded_height_alignment(self) -> u32 {
        2
    }

    /// Byte count of one luma row of `width` samples.
    pub const fn luma_row_bytes(self, width: u32) -> usize {
        width as usize * self.bytes_per_luma_sample() as usize
    }

    /// Byte count of one chroma row for a luma width of `width` pixels.
    pub const fn chroma_row_bytes(self, width: u32) -> usize {
        width.div_ceil(2) as usize * self.bytes_per_chroma_pair() as usize
    }

    /// Human-readable format name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Nv12 => "NV12",
            Self::P010 => "P010",
        }
    }

    /// Shader uniform discriminator (0 = NV12, 1 = P010).
    pub const fn shader_id(self) -> u32 {
        match self {
            Self::Nv12 => 0,
            Self::P010 => 1,
        }
    }

    #[cfg(windows)]
    pub const fn dxgi_format(self) -> windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT {
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_FORMAT_P010};
        match self {
            Self::Nv12 => DXGI_FORMAT_NV12,
            Self::P010 => DXGI_FORMAT_P010,
        }
    }

    #[cfg(windows)]
    pub const fn from_dxgi_format(
        format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    ) -> Option<Self> {
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_FORMAT_P010};
        if format.0 == DXGI_FORMAT_NV12.0 {
            Some(Self::Nv12)
        } else if format.0 == DXGI_FORMAT_P010.0 {
            Some(Self::P010)
        } else {
            None
        }
    }

    #[cfg(windows)]
    pub const fn luma_wgpu_format(self) -> wgpu::TextureFormat {
        match self {
            Self::Nv12 => wgpu::TextureFormat::R8Unorm,
            Self::P010 => wgpu::TextureFormat::R16Unorm,
        }
    }

    #[cfg(windows)]
    pub const fn chroma_wgpu_format(self) -> wgpu::TextureFormat {
        match self {
            Self::Nv12 => wgpu::TextureFormat::Rg8Unorm,
            Self::P010 => wgpu::TextureFormat::Rg16Unorm,
        }
    }

    /// Extra `wgpu::Features` required to wrap this pixel format's planes.
    #[cfg(windows)]
    pub const fn required_wgpu_features(self) -> wgpu::Features {
        match self {
            Self::Nv12 => wgpu::Features::empty(),
            Self::P010 => wgpu::Features::TEXTURE_FORMAT_16BIT_NORM,
        }
    }
}

/// Coded (GPU-allocated) vs display (visible cropped) dimensions of a shared
/// video surface.
///
/// Decoders and D3D11/D3D12 cross-API plane views require aligned surface
/// pitches (`coded_width`, `coded_height`), while real videos have arbitrary
/// visible sizes such as `854x480` or `1366x768`. Pairing both dimensions lets
/// shaders clamp sampling strictly to `[0..display_width, 0..display_height]`
/// so padding pixels never bleed into the visible image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SurfaceDimensions {
    pub display_width: u32,
    pub display_height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
}

impl SurfaceDimensions {
    /// Compute aligned coded dimensions for an arbitrary visible display size.
    pub fn for_display(
        display_width: u32,
        display_height: u32,
        format: SurfacePixelFormat,
    ) -> Result<Self, BridgeError> {
        if display_width == 0 || display_height == 0 {
            return Err(BridgeError::InvalidDimensions);
        }
        let coded_width = align_up_checked(display_width, format.coded_width_alignment())
            .ok_or(BridgeError::InvalidDimensions)?;
        let coded_height = align_up_checked(display_height, format.coded_height_alignment())
            .ok_or(BridgeError::InvalidDimensions)?;
        Ok(Self {
            display_width,
            display_height,
            coded_width,
            coded_height,
        })
    }

    /// Validate caller-supplied coded and display dimensions for an existing
    /// shared surface.
    pub fn from_coded_and_display(
        coded_width: u32,
        coded_height: u32,
        display_width: u32,
        display_height: u32,
        format: SurfacePixelFormat,
    ) -> Result<Self, BridgeError> {
        if coded_width == 0
            || coded_height == 0
            || display_width == 0
            || display_height == 0
            || !coded_width.is_multiple_of(2)
            || !coded_height.is_multiple_of(2)
            || display_width > coded_width
            || display_height > coded_height
        {
            return Err(BridgeError::InvalidDimensions);
        }
        if !coded_width.is_multiple_of(format.coded_width_alignment()) {
            return Err(BridgeError::Unsupported(
                "shared surface coded width must be 64-pixel aligned for D3D12 plane-view pitch",
            ));
        }
        Ok(Self {
            display_width,
            display_height,
            coded_width,
            coded_height,
        })
    }

    /// True when the GPU surface has padding pixels beyond the visible area.
    pub const fn is_cropped(&self) -> bool {
        self.display_width < self.coded_width || self.display_height < self.coded_height
    }

    /// Chroma plane coded dimensions (half resolution).
    pub const fn chroma_coded_size(&self) -> (u32, u32) {
        (self.coded_width / 2, self.coded_height / 2)
    }

    /// Chroma plane visible dimensions (rounded up for odd display sizes).
    pub const fn chroma_display_size(&self) -> (u32, u32) {
        (
            self.display_width.div_ceil(2),
            self.display_height.div_ceil(2),
        )
    }

    /// Normalized UV crop bounds for texture sampling shaders.
    ///
    /// `*_uv_max` sits at the center of the last visible texel (`(display - 0.5) / coded`)
    /// so bilinear hardware samplers never blend padding texels into the right
    /// or bottom edge of the visible picture.
    pub fn crop_uv_bounds(&self) -> CropUvBounds {
        let cw = self.coded_width as f32;
        let ch = self.coded_height as f32;
        let dw = self.display_width as f32;
        let dh = self.display_height as f32;
        let (chroma_cw, chroma_ch) = self.chroma_coded_size();
        let (chroma_dw, chroma_dh) = self.chroma_display_size();
        let ccw = chroma_cw as f32;
        let cch = chroma_ch as f32;
        let cdw = chroma_dw as f32;
        let cdh = chroma_dh as f32;
        CropUvBounds {
            luma_uv_scale: [dw / cw, dh / ch],
            luma_uv_max: [((dw - 0.5) / cw).max(0.0), ((dh - 0.5) / ch).max(0.0)],
            chroma_uv_scale: [cdw / ccw, cdh / cch],
            chroma_uv_max: [((cdw - 0.5) / ccw).max(0.0), ((cdh - 0.5) / cch).max(0.0)],
            viewport_rect: [0, 0, self.display_width, self.display_height],
        }
    }
}

/// Normalized UV bounds and integer viewport rectangle for sampling a cropped
/// coded video surface without edge bleed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CropUvBounds {
    /// `[display_width / coded_width, display_height / coded_height]`.
    pub luma_uv_scale: [f32; 2],
    /// Maximum safe bilinear UV for luma: `[(display_w - 0.5) / coded_w, ...]`.
    pub luma_uv_max: [f32; 2],
    /// `[chroma_display_w / chroma_coded_w, chroma_display_h / chroma_coded_h]`.
    pub chroma_uv_scale: [f32; 2],
    /// Maximum safe bilinear UV for chroma: `[(chroma_display_w - 0.5) / chroma_coded_w, ...]`.
    pub chroma_uv_max: [f32; 2],
    /// Visible integer viewport `[x, y, width, height]`.
    pub viewport_rect: [u32; 4],
}

/// YCbCr color matrix / source primaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ColorSpace {
    #[default]
    Bt709,
    Bt2020,
    Bt601,
}

impl ColorSpace {
    pub const fn shader_id(self) -> u32 {
        match self {
            Self::Bt709 => 0,
            Self::Bt2020 => 1,
            Self::Bt601 => 2,
        }
    }
}

/// Optical-electrical transfer function of the video stream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TransferFunction {
    /// Standard dynamic range (BT.709 / sRGB).
    #[default]
    Sdr,
    /// HDR10 SMPTE ST 2084 / ITU-R BT.2100 Perceptual Quantizer.
    Pq,
    /// ITU-R BT.2100 Hybrid Log-Gamma.
    Hlg,
}

impl TransferFunction {
    pub const fn shader_id(self) -> u32 {
        match self {
            Self::Sdr => 0,
            Self::Pq => 1,
            Self::Hlg => 2,
        }
    }
}

/// YCbCr quantization range.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ColorRange {
    /// Studio / narrow range (8-bit: Y 16..235, C 16..240; 10-bit: Y 64..940, C 64..960).
    #[default]
    Limited,
    /// Full / PC range (8-bit: 0..255; 10-bit: 0..1023).
    Full,
}

impl ColorRange {
    pub const fn shader_id(self) -> u32 {
        match self {
            Self::Limited => 0,
            Self::Full => 1,
        }
    }
}

/// Complete colorimetry description passed to the unified YUV -> RGBA compute
/// shader.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Colorimetry {
    pub color_space: ColorSpace,
    pub transfer: TransferFunction,
    pub range: ColorRange,
}

impl Default for Colorimetry {
    fn default() -> Self {
        Self::BT709_LIMITED
    }
}

impl Colorimetry {
    /// Standard HD SDR (BT.709, SDR, limited range).
    pub const BT709_LIMITED: Self = Self {
        color_space: ColorSpace::Bt709,
        transfer: TransferFunction::Sdr,
        range: ColorRange::Limited,
    };

    /// Full-range BT.709 SDR.
    pub const BT709_FULL: Self = Self {
        color_space: ColorSpace::Bt709,
        transfer: TransferFunction::Sdr,
        range: ColorRange::Full,
    };

    /// HDR10 (BT.2020 NCL, SMPTE ST 2084 PQ, limited range).
    pub const BT2020_PQ: Self = Self {
        color_space: ColorSpace::Bt2020,
        transfer: TransferFunction::Pq,
        range: ColorRange::Limited,
    };

    /// Broadcast HDR HLG (BT.2020 NCL, BT.2100 HLG, limited range).
    pub const BT2020_HLG: Self = Self {
        color_space: ColorSpace::Bt2020,
        transfer: TransferFunction::Hlg,
        range: ColorRange::Limited,
    };

    /// BT.2020 SDR (wide-gamut SDR, limited range).
    pub const BT2020_SDR: Self = Self {
        color_space: ColorSpace::Bt2020,
        transfer: TransferFunction::Sdr,
        range: ColorRange::Limited,
    };

    /// Standard definition BT.601 limited range.
    pub const BT601_LIMITED: Self = Self {
        color_space: ColorSpace::Bt601,
        transfer: TransferFunction::Sdr,
        range: ColorRange::Limited,
    };

    /// Build the 32-byte uniform buffer payload for [`crate::YUV_TO_RGBA_WGSL`].
    pub const fn to_shader_params(
        self,
        dimensions: SurfaceDimensions,
        format: SurfacePixelFormat,
    ) -> YuvShaderParams {
        YuvShaderParams {
            display_width: dimensions.display_width,
            display_height: dimensions.display_height,
            coded_width: dimensions.coded_width,
            coded_height: dimensions.coded_height,
            pixel_format: format.shader_id(),
            color_space: self.color_space.shader_id(),
            transfer: self.transfer.shader_id(),
            color_range: self.range.shader_id(),
        }
    }
}

/// Uniform buffer layout matching `Params` in [`crate::YUV_TO_RGBA_WGSL`].
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct YuvShaderParams {
    pub display_width: u32,
    pub display_height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    pub pixel_format: u32,
    pub color_space: u32,
    pub transfer: u32,
    pub color_range: u32,
}

impl YuvShaderParams {
    /// Byte size of the uniform buffer (`32` bytes, 16-byte WGSL aligned).
    pub const BYTE_SIZE: usize = 32;

    /// Serialize to little-endian bytes for `wgpu::Queue::write_buffer`.
    pub fn to_bytes(&self) -> [u8; Self::BYTE_SIZE] {
        let mut out = [0u8; Self::BYTE_SIZE];
        let words = [
            self.display_width,
            self.display_height,
            self.coded_width,
            self.coded_height,
            self.pixel_format,
            self.color_space,
            self.transfer,
            self.color_range,
        ];
        for (i, word) in words.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_le_bytes());
        }
        out
    }
}

/// Pack a 10-bit sample (`0..=1023`) into Microsoft P010 layout (10 active bits
/// in the high bits, low 6 bits zero).
#[inline]
pub const fn pack_p010_sample(sample_10bit: u16) -> u16 {
    (sample_10bit & 0x03ff) << 6
}

/// Unpack a Microsoft P010 16-bit sample to its 10-bit code (`0..=1023`).
#[inline]
pub const fn unpack_p010_sample(p010_word: u16) -> u16 {
    p010_word >> 6
}

fn align_up_checked(value: u32, alignment: u32) -> Option<u32> {
    let rem = value % alignment;
    if rem == 0 {
        Some(value)
    } else {
        value.checked_add(alignment - rem)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligns_common_and_unaligned_video_dimensions() {
        let cases = [
            (854, 480, 896, 480, true),
            (1280, 720, 1280, 720, false),
            (1366, 768, 1408, 768, true),
            (1920, 1080, 1920, 1080, false),
            (3840, 2160, 3840, 2160, false),
            (96, 48, 128, 48, true),
            (853, 481, 896, 482, true),
        ];
        for format in [SurfacePixelFormat::Nv12, SurfacePixelFormat::P010] {
            for (dw, dh, cw, ch, cropped) in cases {
                let dims = SurfaceDimensions::for_display(dw, dh, format).unwrap();
                assert_eq!(dims.display_width, dw);
                assert_eq!(dims.display_height, dh);
                assert_eq!(dims.coded_width, cw);
                assert_eq!(dims.coded_height, ch);
                assert_eq!(dims.is_cropped(), cropped);
                assert_eq!(dims.coded_width % 64, 0);
                assert_eq!(dims.coded_height % 2, 0);
            }
        }
    }

    #[test]
    fn rejects_zero_or_overflow_dimensions() {
        assert!(matches!(
            SurfaceDimensions::for_display(0, 480, SurfacePixelFormat::Nv12),
            Err(BridgeError::InvalidDimensions)
        ));
        assert!(matches!(
            SurfaceDimensions::for_display(854, 0, SurfacePixelFormat::P010),
            Err(BridgeError::InvalidDimensions)
        ));
        assert!(matches!(
            SurfaceDimensions::for_display(u32::MAX, 480, SurfacePixelFormat::Nv12),
            Err(BridgeError::InvalidDimensions)
        ));
    }

    #[test]
    fn validates_coded_and_display_bounds() {
        assert!(matches!(
            SurfaceDimensions::from_coded_and_display(96, 48, 96, 48, SurfacePixelFormat::Nv12),
            Err(BridgeError::Unsupported(_))
        ));
        assert!(matches!(
            SurfaceDimensions::from_coded_and_display(128, 48, 130, 48, SurfacePixelFormat::Nv12),
            Err(BridgeError::InvalidDimensions)
        ));
        let ok =
            SurfaceDimensions::from_coded_and_display(896, 480, 854, 480, SurfacePixelFormat::P010)
                .unwrap();
        assert!(ok.is_cropped());
        assert_eq!(ok.chroma_coded_size(), (448, 240));
        assert_eq!(ok.chroma_display_size(), (427, 240));
    }

    #[test]
    fn crop_uv_bounds_stay_strictly_inside_visible_texel_centers() {
        let dims = SurfaceDimensions::for_display(854, 480, SurfacePixelFormat::Nv12).unwrap();
        let bounds = dims.crop_uv_bounds();
        assert_eq!(bounds.viewport_rect, [0, 0, 854, 480]);
        assert!((bounds.luma_uv_scale[0] - 854.0 / 896.0).abs() < 1e-6);
        assert!((bounds.luma_uv_scale[1] - 1.0).abs() < 1e-6);
        assert!(bounds.luma_uv_max[0] < bounds.luma_uv_scale[0]);
        assert!((bounds.luma_uv_max[0] - 853.5 / 896.0).abs() < 1e-6);
        assert!((bounds.chroma_uv_max[0] - 426.5 / 448.0).abs() < 1e-6);
    }

    #[test]
    fn p010_pack_unpack_and_shader_params_layout() {
        assert_eq!(pack_p010_sample(64), 64 << 6);
        assert_eq!(pack_p010_sample(940), 940 << 6);
        assert_eq!(pack_p010_sample(512), 512 << 6);
        assert_eq!(unpack_p010_sample(pack_p010_sample(1023)), 1023);

        let dims = SurfaceDimensions::for_display(1366, 768, SurfacePixelFormat::P010).unwrap();
        let params = Colorimetry::BT2020_PQ.to_shader_params(dims, SurfacePixelFormat::P010);
        let bytes = params.to_bytes();
        assert_eq!(bytes.len(), YuvShaderParams::BYTE_SIZE);
        assert_eq!(u32::from_le_bytes(bytes[0..4].try_into().unwrap()), 1366);
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 768);
        assert_eq!(u32::from_le_bytes(bytes[8..12].try_into().unwrap()), 1408);
        assert_eq!(u32::from_le_bytes(bytes[12..16].try_into().unwrap()), 768);
        assert_eq!(u32::from_le_bytes(bytes[16..20].try_into().unwrap()), 1); // P010
        assert_eq!(u32::from_le_bytes(bytes[20..24].try_into().unwrap()), 1); // BT.2020
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 1); // PQ
        assert_eq!(u32::from_le_bytes(bytes[28..32].try_into().unwrap()), 0); // Limited
    }

    #[test]
    fn format_row_byte_counts_match_packing() {
        assert_eq!(SurfacePixelFormat::Nv12.bit_depth(), 8);
        assert_eq!(SurfacePixelFormat::P010.bit_depth(), 10);
        assert_eq!(SurfacePixelFormat::Nv12.luma_row_bytes(854), 854);
        assert_eq!(SurfacePixelFormat::Nv12.chroma_row_bytes(854), 854);
        assert_eq!(SurfacePixelFormat::P010.luma_row_bytes(854), 1708);
        assert_eq!(SurfacePixelFormat::P010.chroma_row_bytes(854), 1708);
        // Odd display width rounds chroma pair count up.
        assert_eq!(SurfacePixelFormat::Nv12.chroma_row_bytes(853), 854);
        assert_eq!(SurfacePixelFormat::P010.chroma_row_bytes(853), 1708);
    }
}

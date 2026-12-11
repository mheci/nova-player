//! Windows D3D11VA hardware video decode for Nova.
//!
//! This crate talks to D3D11/DXVA directly through the `windows` crate. It
//! never links FFmpeg, mpv, or a C codec library, and it does not convert
//! colour on the CPU: decoded pictures stay `NV12` (8-bit) or `P010` (10-bit)
//! textures on the GPU.
//!
//! Supported hardware decode paths:
//! - H.264 (`H264_VLD_NOFGT`, 8-bit 4:2:0 `NV12`)
//! - HEVC Main (`HEVC_VLD_MAIN`, 8-bit 4:2:0 `NV12`)
//! - HEVC Main10 (`HEVC_VLD_MAIN10`, 10-bit 4:2:0 `P010`)
//!
//! Hardware capability probing ([`HwDecoder::probe_capabilities`]) also
//! inspects GPU support for VP9 Profile 0/2 and AV1 Profile 0/1 cleanly via
//! `ID3D11VideoDevice` without crashing on unsupported adapters.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorKind {
    Unsupported,
    Device,
    Bitstream,
    Decode,
    ReconfigureRequired,
}

/// Typed diagnostic explaining why hardware decode cannot handle a stream and
/// callers should fall back to software decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FallbackReason {
    /// The GPU driver does not expose a compatible D3D11VA profile/format.
    HardwareProfileUnavailable,
    /// The driver did not advertise a usable DXVA decoder config.
    DecoderConfigUnavailable,
    /// Bit depth is outside the supported 8-bit / 10-bit D3D11VA surface set.
    UnsupportedBitDepth,
    /// Chroma subsampling is not 4:2:0.
    UnsupportedChromaSubsampling,
    /// Interlaced or MBAFF stream requires software or deinterlace fallback.
    InterlacedVideo,
    /// Bitstream uses an unimplemented DXVA feature (e.g. tiles, SPS RPS, LTR,
    /// scaling lists, FMO, multi-slice).
    UnsupportedBitstreamFeature,
    /// D3D11 video device could not be initialized on this machine.
    DeviceUnavailable,
}

impl fmt::Display for FallbackReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HardwareProfileUnavailable => f.write_str("hardware profile unavailable"),
            Self::DecoderConfigUnavailable => f.write_str("decoder configuration unavailable"),
            Self::UnsupportedBitDepth => f.write_str("unsupported bit depth"),
            Self::UnsupportedChromaSubsampling => f.write_str("unsupported chroma subsampling"),
            Self::InterlacedVideo => f.write_str("interlaced video unsupported"),
            Self::UnsupportedBitstreamFeature => f.write_str("unsupported bitstream feature"),
            Self::DeviceUnavailable => f.write_str("D3D11 video device unavailable"),
        }
    }
}

/// Output pixel format of the D3D11VA decoder texture array.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum OutputFormat {
    /// 8-bit 4:2:0 semi-planar (`DXGI_FORMAT_NV12`).
    #[default]
    Nv12,
    /// 10-bit 4:2:0 semi-planar (`DXGI_FORMAT_P010`, 10 active bits in MSBs).
    P010,
}

impl OutputFormat {
    /// Bits per channel (8 for NV12, 10 for P010).
    pub const fn bit_depth(self) -> u8 {
        match self {
            Self::Nv12 => 8,
            Self::P010 => 10,
        }
    }

    /// Bytes per luma sample (1 for NV12, 2 for P010).
    pub const fn bytes_per_luma_sample(self) -> usize {
        match self {
            Self::Nv12 => 1,
            Self::P010 => 2,
        }
    }

    /// Human-readable format name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Nv12 => "NV12",
            Self::P010 => "P010",
        }
    }
}

/// Structured notification returned when an incoming access unit changes
/// resolution or bit depth / pixel format and the decoder must be reconfigured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReconfigureRequest {
    pub codec: Codec,
    pub old_coded_width: u32,
    pub old_coded_height: u32,
    pub new_coded_width: u32,
    pub new_coded_height: u32,
    pub new_display_width: u32,
    pub new_display_height: u32,
    pub old_format: OutputFormat,
    pub new_format: OutputFormat,
}

#[derive(Debug, Clone)]
pub struct Error {
    kind: ErrorKind,
    message: String,
    fallback_reason: Option<FallbackReason>,
    reconfigure: Option<ReconfigureRequest>,
}

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            fallback_reason: None,
            reconfigure: None,
        }
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Unsupported, message)
    }

    pub fn unsupported_with_reason(reason: FallbackReason, message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Unsupported,
            message: message.into(),
            fallback_reason: Some(reason),
            reconfigure: None,
        }
    }

    pub fn reconfigure(request: ReconfigureRequest, message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::ReconfigureRequired,
            message: message.into(),
            fallback_reason: None,
            reconfigure: Some(request),
        }
    }

    pub fn device(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Device, message)
    }

    pub fn bitstream(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Bitstream, message)
    }

    pub fn decode(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Decode, message)
    }

    pub fn kind(&self) -> &ErrorKind {
        &self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    /// Optional typed reason for software-decode fallback diagnostics.
    pub fn fallback_reason(&self) -> Option<FallbackReason> {
        self.fallback_reason
    }

    /// Non-`None` when the decoder signaled a dynamic resolution or format
    /// change that can be handled by calling [`HwDecoder::reconfigure`].
    pub fn reconfigure_request(&self) -> Option<&ReconfigureRequest> {
        self.reconfigure.as_ref()
    }

    /// True when this error is a recoverable dynamic resolution/format
    /// reconfiguration signal.
    pub fn requires_reconfigure(&self) -> bool {
        self.kind == ErrorKind::ReconfigureRequired
    }

    /// True when callers should gracefully fall back to software decoding.
    pub fn should_fallback_to_software(&self) -> bool {
        self.kind == ErrorKind::Unsupported || self.fallback_reason.is_some()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    Hevc,
}

/// Hardware support details for a single D3D11VA decoder profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileSupport {
    pub supported: bool,
    pub profile_name: String,
    pub profile_guid: String,
    pub nv12_supported: bool,
    pub p010_supported: bool,
    pub max_bit_depth: u8,
}

impl ProfileSupport {
    pub fn unsupported(profile_name: impl Into<String>, profile_guid: impl Into<String>) -> Self {
        Self {
            supported: false,
            profile_name: profile_name.into(),
            profile_guid: profile_guid.into(),
            nv12_supported: false,
            p010_supported: false,
            max_bit_depth: 0,
        }
    }
}

/// Comprehensive hardware decode capability snapshot probed via
/// `ID3D11VideoDevice`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HwDecodeCapabilities {
    pub adapter: String,
    pub adapter_luid: (u32, i32),
    pub reported_profile_count: u32,
    pub h264: ProfileSupport,
    pub hevc_main: ProfileSupport,
    pub hevc_main10: ProfileSupport,
    pub vp9_profile0: ProfileSupport,
    pub vp9_profile2: ProfileSupport,
    pub av1_profile0: ProfileSupport,
    pub av1_profile1: ProfileSupport,
    pub shared_nv12_supported: bool,
    pub shared_p010_supported: bool,
}

impl HwDecodeCapabilities {
    /// Whether the adapter supports decoding `codec` into `format`.
    pub fn supports(&self, codec: Codec, format: OutputFormat) -> bool {
        match (codec, format) {
            (Codec::H264, OutputFormat::Nv12) => self.h264.supported && self.h264.nv12_supported,
            (Codec::H264, OutputFormat::P010) => false,
            (Codec::Hevc, OutputFormat::Nv12) => {
                self.hevc_main.supported && self.hevc_main.nv12_supported
            }
            (Codec::Hevc, OutputFormat::P010) => {
                self.hevc_main10.supported && self.hevc_main10.p010_supported
            }
        }
    }

    /// True if 10-bit HEVC Main10 (`P010`) hardware decode is supported.
    pub fn supports_hevc_main10(&self) -> bool {
        self.hevc_main10.supported && self.hevc_main10.p010_supported
    }

    /// True if 8-bit or 10-bit VP9 hardware decode is reported by the GPU.
    pub fn supports_vp9(&self) -> bool {
        self.vp9_profile0.supported || self.vp9_profile2.supported
    }

    /// True if AV1 hardware decode is reported by the GPU.
    pub fn supports_av1(&self) -> bool {
        self.av1_profile0.supported || self.av1_profile1.supported
    }
}

/// What `HwDecoder::probe` found on this machine. A negative result is data,
/// not an error: unsupported profiles come back as `Err(Unsupported)`.
#[derive(Clone, Debug)]
pub struct ProbeInfo {
    pub adapter: String,
    pub codec: Codec,
    pub profile: String,
    pub profile_guid: String,
    pub config_count: u32,
    pub config_bitstream_raw: u32,
    pub config_min_render_targets: u16,
    pub nv12_supported: bool,
    pub p010_supported: bool,
    pub output_format: OutputFormat,
    pub decoder_created: bool,
    pub texture_width: u32,
    pub texture_height: u32,
    pub shared_handle: bool,
    pub texture_bind_flags: u32,
    pub texture_misc_flags: u32,
}

/// Metadata describing the decoder's shared GPU surface array and cross-API
/// fence, ready to hand to `nova-d3d11-wgpu`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedSurfaceExport {
    /// DXGI shared NT handle (`HANDLE` as `isize`) for the texture array.
    pub shared_handle: isize,
    /// Shared `ID3D11Fence` NT handle (`HANDLE` as `isize`), if supported.
    pub fence_shared_handle: Option<isize>,
    /// Borrowed `ID3D11Device*` pointer (valid while `HwDecoder` is alive).
    pub device_ptr: usize,
    /// Borrowed `ID3D11DeviceContext*` pointer (valid while `HwDecoder` is alive).
    pub context_ptr: usize,
    /// Borrowed `ID3D11Texture2D*` pointer for the output array texture.
    pub texture_ptr: usize,
    pub format: OutputFormat,
    pub texture_width: u32,
    pub texture_height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    pub display_width: u32,
    pub display_height: u32,
    pub array_size: u32,
    pub adapter_luid: (u32, i32),
}

/// Per-frame zero-copy handoff metadata produced by
/// [`HwDecoder::export_frame_zero_copy`], ready to feed directly into
/// `nova-d3d11-wgpu` (`D3d11VideoSurface::from_shared_handle_isize`) with zero
/// CPU `Map()` readback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameExportMetadata {
    pub pts: i64,
    pub slot: u32,
    pub format: OutputFormat,
    pub coded_width: u32,
    pub coded_height: u32,
    pub display_width: u32,
    pub display_height: u32,
    pub texture_width: u32,
    pub texture_height: u32,
    /// Shared NT handle (`GENERIC_ALL`) of the 1-slice 64-aligned export texture.
    pub shared_handle: isize,
    /// Shared NT handle (`GENERIC_ALL`) of the cross-API `ID3D11Fence`.
    pub fence_shared_handle: Option<isize>,
    /// Monotonic fence value signalled after the GPU copy into the export texture.
    pub fence_value: u64,
    /// Adapter LUID `(LowPart, HighPart)` for verifying same-GPU D3D12 import.
    pub adapter_luid: (u32, i32),
}

/// One decoded picture. `slot` selects the array slice in the decoder-owned
/// `NV12` or `P010` texture. The frame holds a lease on that slot until it is
/// dropped, so the decoder never writes over a picture the caller still owns.
#[derive(Debug)]
pub struct DecodedFrame {
    pub pts: i64,
    pub slot: u32,
    pub width: u32,
    pub height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    pub format: OutputFormat,
    #[cfg(windows)]
    pub(crate) _lease: Option<d3d11::FrameLease>,
}

/// Visible 8-bit luma plane copied back for verification only.
#[derive(Clone, Debug)]
pub struct LumaPlane {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
    pub min: u8,
    pub max: u8,
    pub mean: f64,
    pub hash: u64,
}

/// Visible 16-bit (P010 MSB-aligned 10-bit) luma plane copied back for
/// verification only.
#[derive(Clone, Debug)]
pub struct LumaPlane16 {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u16>,
    pub min_10bit: u16,
    pub max_10bit: u16,
    pub mean_10bit: f64,
    pub hash: u64,
}

/// Compute a D3D12-pitch-compatible 64-pixel-aligned surface width and
/// 16-pixel-aligned surface height for D3D11VA output textures.
pub const fn align_surface_dimensions(coded_width: u32, coded_height: u32) -> (u32, u32) {
    let w = coded_width.div_ceil(64) * 64;
    let h = coded_height.div_ceil(16) * 16;
    (w, h)
}

#[cfg(windows)]
mod bitstream;
#[cfg(windows)]
mod d3d11;
#[cfg(windows)]
mod dxva;
#[cfg(windows)]
mod hevc;

#[cfg(windows)]
pub use d3d11::HwDecoder;

#[cfg(not(windows))]
mod stub;
#[cfg(not(windows))]
pub use stub::HwDecoder;

mod session;
pub use session::{classify_fallback, HwDecodeSession, HwSessionStats, ZeroCopyDecodedFrame};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn align_surface_dimensions_keeps_64_pixel_width_alignment() {
        assert_eq!(align_surface_dimensions(854, 480), (896, 480));
        assert_eq!(align_surface_dimensions(1280, 720), (1280, 720));
        assert_eq!(align_surface_dimensions(1366, 768), (1408, 768));
        assert_eq!(align_surface_dimensions(1920, 1080), (1920, 1088));
        assert_eq!(align_surface_dimensions(3840, 2160), (3840, 2160));
    }

    #[test]
    fn error_diagnostics_classify_reconfigure_and_fallback() {
        let req = ReconfigureRequest {
            codec: Codec::Hevc,
            old_coded_width: 1920,
            old_coded_height: 1088,
            new_coded_width: 3840,
            new_coded_height: 2160,
            new_display_width: 3840,
            new_display_height: 2160,
            old_format: OutputFormat::Nv12,
            new_format: OutputFormat::P010,
        };
        let reconf = Error::reconfigure(req, "HEVC resolution change");
        assert!(reconf.requires_reconfigure());
        assert!(!reconf.should_fallback_to_software());
        assert_eq!(reconf.reconfigure_request(), Some(&req));

        let fallback = Error::unsupported_with_reason(
            FallbackReason::UnsupportedBitDepth,
            "12-bit HEVC unsupported",
        );
        assert!(!fallback.requires_reconfigure());
        assert!(fallback.should_fallback_to_software());
        assert_eq!(
            fallback.fallback_reason(),
            Some(FallbackReason::UnsupportedBitDepth)
        );
    }

    #[test]
    fn capabilities_helper_queries_match_profiles() {
        let caps = HwDecodeCapabilities {
            adapter: "Mock GPU".into(),
            adapter_luid: (1, 0),
            reported_profile_count: 5,
            h264: ProfileSupport {
                supported: true,
                profile_name: "H264_VLD_NOFGT".into(),
                profile_guid: "0".into(),
                nv12_supported: true,
                p010_supported: false,
                max_bit_depth: 8,
            },
            hevc_main: ProfileSupport {
                supported: true,
                profile_name: "HEVC_VLD_MAIN".into(),
                profile_guid: "1".into(),
                nv12_supported: true,
                p010_supported: false,
                max_bit_depth: 8,
            },
            hevc_main10: ProfileSupport {
                supported: true,
                profile_name: "HEVC_VLD_MAIN10".into(),
                profile_guid: "2".into(),
                nv12_supported: false,
                p010_supported: true,
                max_bit_depth: 10,
            },
            vp9_profile0: ProfileSupport::unsupported("VP9_VLD_PROFILE0", "3"),
            vp9_profile2: ProfileSupport::unsupported("VP9_VLD_10BIT_PROFILE2", "4"),
            av1_profile0: ProfileSupport {
                supported: true,
                profile_name: "AV1_VLD_PROFILE0".into(),
                profile_guid: "5".into(),
                nv12_supported: true,
                p010_supported: true,
                max_bit_depth: 10,
            },
            av1_profile1: ProfileSupport::unsupported("AV1_VLD_PROFILE1", "6"),
            shared_nv12_supported: true,
            shared_p010_supported: true,
        };
        assert!(caps.supports(Codec::H264, OutputFormat::Nv12));
        assert!(!caps.supports(Codec::H264, OutputFormat::P010));
        assert!(caps.supports(Codec::Hevc, OutputFormat::Nv12));
        assert!(caps.supports(Codec::Hevc, OutputFormat::P010));
        assert!(caps.supports_hevc_main10());
        assert!(!caps.supports_vp9());
        assert!(caps.supports_av1());
    }

    #[test]
    fn classify_fallback_distinguishes_reconfigure_and_unsupported_errors() {
        let req = ReconfigureRequest {
            codec: Codec::Hevc,
            old_coded_width: 1280,
            old_coded_height: 720,
            new_coded_width: 1920,
            new_coded_height: 1088,
            new_display_width: 1920,
            new_display_height: 1080,
            old_format: OutputFormat::Nv12,
            new_format: OutputFormat::P010,
        };
        assert_eq!(classify_fallback(&Error::reconfigure(req, "resize")), None);
        assert_eq!(
            classify_fallback(&Error::unsupported_with_reason(
                FallbackReason::InterlacedVideo,
                "interlaced"
            )),
            Some(FallbackReason::InterlacedVideo)
        );
        assert_eq!(
            classify_fallback(&Error::unsupported("generic unsupported")),
            Some(FallbackReason::UnsupportedBitstreamFeature)
        );
        assert_eq!(classify_fallback(&Error::decode("transient")), None);
    }
}

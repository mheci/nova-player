use crate::{
    Codec, DecodedFrame, Error, FallbackReason, FrameExportMetadata, HwDecodeCapabilities,
    LumaPlane, LumaPlane16, OutputFormat, ProbeInfo, Result, SharedSurfaceExport,
};

const UNSUPPORTED_MSG: &str = "D3D11VA hardware decode is Windows-only";

pub struct HwDecoder;

impl HwDecoder {
    pub fn probe_capabilities() -> Result<HwDecodeCapabilities> {
        Err(Error::unsupported_with_reason(
            FallbackReason::DeviceUnavailable,
            UNSUPPORTED_MSG,
        ))
    }

    pub fn probe(_codec: Codec, _width: u32, _height: u32) -> Result<ProbeInfo> {
        Err(Error::unsupported_with_reason(
            FallbackReason::DeviceUnavailable,
            UNSUPPORTED_MSG,
        ))
    }

    pub fn probe_with_format(
        _codec: Codec,
        _output_format: OutputFormat,
        _width: u32,
        _height: u32,
    ) -> Result<ProbeInfo> {
        Err(Error::unsupported_with_reason(
            FallbackReason::DeviceUnavailable,
            UNSUPPORTED_MSG,
        ))
    }

    pub fn new(
        _codec: Codec,
        _width: u32,
        _height: u32,
        _extra_data: Option<&[u8]>,
    ) -> Result<Self> {
        Err(Error::unsupported_with_reason(
            FallbackReason::DeviceUnavailable,
            UNSUPPORTED_MSG,
        ))
    }

    pub fn new_with_format(
        _codec: Codec,
        _output_format: OutputFormat,
        _width: u32,
        _height: u32,
        _extra_data: Option<&[u8]>,
    ) -> Result<Self> {
        Err(Error::unsupported_with_reason(
            FallbackReason::DeviceUnavailable,
            UNSUPPORTED_MSG,
        ))
    }

    pub fn codec(&self) -> Codec {
        Codec::H264
    }

    pub fn output_format(&self) -> OutputFormat {
        OutputFormat::Nv12
    }

    pub fn adapter(&self) -> &str {
        ""
    }

    pub fn profile_name(&self) -> &str {
        ""
    }

    pub fn config_bitstream_raw(&self) -> u32 {
        0
    }

    pub fn frames_decoded(&self) -> u64 {
        0
    }

    pub fn display_size(&self) -> (u32, u32) {
        (0, 0)
    }

    pub fn coded_size(&self) -> (u32, u32) {
        (0, 0)
    }

    pub fn texture_size(&self) -> (u32, u32) {
        (0, 0)
    }

    pub fn texture_ptr(&self) -> Option<usize> {
        None
    }

    pub fn resource_ptr(&self) -> Option<usize> {
        None
    }

    pub fn shared_handle(&self) -> Option<isize> {
        None
    }

    pub fn output_view_ptr(&self, _slot: u32) -> Option<usize> {
        None
    }

    pub fn surface_export(&self) -> Option<SharedSurfaceExport> {
        None
    }

    pub fn reconfigure(&mut self) -> Result<()> {
        Err(Error::unsupported_with_reason(
            FallbackReason::DeviceUnavailable,
            UNSUPPORTED_MSG,
        ))
    }

    pub fn export_frame_zero_copy(&mut self, _frame: &DecodedFrame) -> Result<FrameExportMetadata> {
        Err(Error::unsupported_with_reason(
            FallbackReason::DeviceUnavailable,
            UNSUPPORTED_MSG,
        ))
    }

    pub fn wait_for_consumer_fence(&self, _value: u64) -> Result<()> {
        Err(Error::unsupported_with_reason(
            FallbackReason::DeviceUnavailable,
            UNSUPPORTED_MSG,
        ))
    }

    pub fn decode_access_unit(
        &mut self,
        _access_unit: &[u8],
        _pts: i64,
    ) -> Result<Option<DecodedFrame>> {
        Err(Error::unsupported_with_reason(
            FallbackReason::DeviceUnavailable,
            UNSUPPORTED_MSG,
        ))
    }

    pub fn read_luma(&mut self, _frame: &DecodedFrame) -> Result<LumaPlane> {
        Err(Error::unsupported_with_reason(
            FallbackReason::DeviceUnavailable,
            UNSUPPORTED_MSG,
        ))
    }

    pub fn read_luma_u16(&mut self, _frame: &DecodedFrame) -> Result<LumaPlane16> {
        Err(Error::unsupported_with_reason(
            FallbackReason::DeviceUnavailable,
            UNSUPPORTED_MSG,
        ))
    }

    pub fn begin_gpu_timing(&mut self) -> Result<()> {
        Err(Error::unsupported_with_reason(
            FallbackReason::DeviceUnavailable,
            UNSUPPORTED_MSG,
        ))
    }

    pub fn end_gpu_timing(&mut self) -> Result<Option<f64>> {
        Err(Error::unsupported_with_reason(
            FallbackReason::DeviceUnavailable,
            UNSUPPORTED_MSG,
        ))
    }
}

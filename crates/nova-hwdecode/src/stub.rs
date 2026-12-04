use crate::{Codec, DecodedFrame, Error, LumaPlane, ProbeInfo, Result};

pub struct HwDecoder;

impl HwDecoder {
    pub fn probe(_codec: Codec, _width: u32, _height: u32) -> Result<ProbeInfo> {
        Err(Error::unsupported(
            "D3D11VA hardware decode is Windows-only in this spike",
        ))
    }

    pub fn new(
        _codec: Codec,
        _width: u32,
        _height: u32,
        _extra_data: Option<&[u8]>,
    ) -> Result<Self> {
        Err(Error::unsupported(
            "D3D11VA hardware decode is Windows-only in this spike",
        ))
    }

    pub fn codec(&self) -> Codec {
        Codec::H264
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

    pub fn decode_access_unit(
        &mut self,
        _access_unit: &[u8],
        _pts: i64,
    ) -> Result<Option<DecodedFrame>> {
        Err(Error::unsupported(
            "D3D11VA hardware decode is Windows-only in this spike",
        ))
    }

    pub fn read_luma(&mut self, _frame: &DecodedFrame) -> Result<LumaPlane> {
        Err(Error::unsupported(
            "D3D11VA hardware decode is Windows-only in this spike",
        ))
    }

    pub fn begin_gpu_timing(&mut self) -> Result<()> {
        Err(Error::unsupported(
            "D3D11VA hardware decode is Windows-only in this spike",
        ))
    }

    pub fn end_gpu_timing(&mut self) -> Result<Option<f64>> {
        Err(Error::unsupported(
            "D3D11VA hardware decode is Windows-only in this spike",
        ))
    }
}

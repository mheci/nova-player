//! Non-Windows stub API for `nova-d3d11-wgpu` so cross-platform workspaces
//! compile cleanly with zero warnings.

use crate::types::{CropUvBounds, SurfaceDimensions, SurfacePixelFormat};
use crate::BridgeError;

const UNSUPPORTED_MSG: &str = "D3D11 -> DX12/wgpu zero-copy bridge is Windows-only";

pub struct D3d11VideoSurface {
    format: SurfacePixelFormat,
    dimensions: SurfaceDimensions,
}

impl D3d11VideoSurface {
    pub fn new(
        _display_width: u32,
        _display_height: u32,
        _format: SurfacePixelFormat,
    ) -> Result<Self, BridgeError> {
        Err(BridgeError::Unsupported(UNSUPPORTED_MSG))
    }

    pub fn format(&self) -> SurfacePixelFormat {
        self.format
    }

    pub fn dimensions(&self) -> SurfaceDimensions {
        self.dimensions
    }

    pub fn display_width(&self) -> u32 {
        self.dimensions.display_width
    }

    pub fn display_height(&self) -> u32 {
        self.dimensions.display_height
    }

    pub fn coded_width(&self) -> u32 {
        self.dimensions.coded_width
    }

    pub fn coded_height(&self) -> u32 {
        self.dimensions.coded_height
    }

    pub fn width(&self) -> u32 {
        self.dimensions.display_width
    }

    pub fn height(&self) -> u32 {
        self.dimensions.display_height
    }

    pub fn signal_decode_done(&self) -> Result<u64, BridgeError> {
        Err(BridgeError::Unsupported(UNSUPPORTED_MSG))
    }

    pub fn wait_for_gpu(&self) -> Result<u64, BridgeError> {
        Err(BridgeError::Unsupported(UNSUPPORTED_MSG))
    }

    pub fn fill_solid_nv12(&self, _y: u8, _u: u8, _v: u8) -> Result<(), BridgeError> {
        Err(BridgeError::Unsupported(UNSUPPORTED_MSG))
    }

    pub fn fill_solid_p010(&self, _y10: u16, _u10: u16, _v10: u16) -> Result<(), BridgeError> {
        Err(BridgeError::Unsupported(UNSUPPORTED_MSG))
    }

    pub fn write_nv12(&self, _luma: &[u8], _chroma: &[u8]) -> Result<(), BridgeError> {
        Err(BridgeError::Unsupported(UNSUPPORTED_MSG))
    }

    pub fn write_p010(&self, _luma: &[u16], _chroma: &[u16]) -> Result<(), BridgeError> {
        Err(BridgeError::Unsupported(UNSUPPORTED_MSG))
    }
}

pub struct D3d11Nv12Texture(D3d11VideoSurface);

impl D3d11Nv12Texture {
    pub fn new(_width: u32, _height: u32) -> Result<Self, BridgeError> {
        Err(BridgeError::Unsupported(UNSUPPORTED_MSG))
    }

    pub fn format(&self) -> SurfacePixelFormat {
        self.0.format()
    }

    pub fn dimensions(&self) -> SurfaceDimensions {
        self.0.dimensions()
    }

    pub fn display_width(&self) -> u32 {
        self.0.display_width()
    }

    pub fn display_height(&self) -> u32 {
        self.0.display_height()
    }

    pub fn coded_width(&self) -> u32 {
        self.0.coded_width()
    }

    pub fn coded_height(&self) -> u32 {
        self.0.coded_height()
    }

    pub fn width(&self) -> u32 {
        self.0.width()
    }

    pub fn height(&self) -> u32 {
        self.0.height()
    }

    pub fn signal_decode_done(&self) -> Result<u64, BridgeError> {
        self.0.signal_decode_done()
    }

    pub fn wait_for_gpu(&self) -> Result<u64, BridgeError> {
        self.0.wait_for_gpu()
    }

    pub fn fill_solid(&self, y: u8, u: u8, v: u8) -> Result<(), BridgeError> {
        self.0.fill_solid_nv12(y, u, v)
    }

    pub fn write_nv12(&self, luma: &[u8], chroma: &[u8]) -> Result<(), BridgeError> {
        self.0.write_nv12(luma, chroma)
    }

    pub fn as_surface(&self) -> &D3d11VideoSurface {
        &self.0
    }

    pub fn into_surface(self) -> D3d11VideoSurface {
        self.0
    }
}

pub struct VideoPlanes {
    format: SurfacePixelFormat,
    dimensions: SurfaceDimensions,
}

impl VideoPlanes {
    pub fn format(&self) -> SurfacePixelFormat {
        self.format
    }

    pub fn dimensions(&self) -> SurfaceDimensions {
        self.dimensions
    }

    pub fn display_width(&self) -> u32 {
        self.dimensions.display_width
    }

    pub fn display_height(&self) -> u32 {
        self.dimensions.display_height
    }

    pub fn coded_width(&self) -> u32 {
        self.dimensions.coded_width
    }

    pub fn coded_height(&self) -> u32 {
        self.dimensions.coded_height
    }

    pub fn crop_uv_bounds(&self) -> CropUvBounds {
        self.dimensions.crop_uv_bounds()
    }
}

pub struct VideoFrame<'a> {
    planes: &'a VideoPlanes,
}

impl VideoFrame<'_> {
    pub fn format(&self) -> SurfacePixelFormat {
        self.planes.format()
    }

    pub fn dimensions(&self) -> SurfaceDimensions {
        self.planes.dimensions()
    }
}

pub type Nv12Planes = VideoPlanes;
pub type Nv12Frame<'a> = VideoFrame<'a>;

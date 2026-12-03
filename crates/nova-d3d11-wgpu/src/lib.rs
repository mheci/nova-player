//! Windows-only D3D11 NV12 -> wgpu bridge, zero-copy on the GPU.
//!
//! [`D3d11Nv12Texture`] owns or wraps a shareable NV12 surface and exports an
//! NT handle; [`import_nv12`] opens that handle on a DX12 wgpu device and wraps
//! the two planes as sampled wgpu textures. No frame pixels travel through CPU
//! memory.
//!
//! Cross-API ordering is part of the API, not a README convention:
//! [`D3d11Nv12Texture::signal_decode_done`] publishes the decoder copy,
//! [`Nv12Planes::wait_on_gpu`] makes the wgpu submission wait for it,
//! [`Nv12Frame::release_to_decoder`] transitions the allocation back to
//! `COMMON`, submits and signals, and [`D3d11Nv12Texture::wait_for_gpu`] gates
//! the decoder's next write. [`Nv12Planes::sample_frame`] combines the wait,
//! the single encoder and the release.
//!
//! See `README.md` for the exact wgpu 30 interop API, capability gates,
//! decoder compatibility and the Vulkan-backend alternative.

#[cfg(windows)]
mod d3d11;
#[cfg(windows)]
mod fence;
#[cfg(windows)]
mod import;

#[cfg(windows)]
pub use d3d11::D3d11Nv12Texture;
#[cfg(windows)]
pub use import::{import_nv12, Nv12Frame, Nv12Planes};

/// Minimal NV12 -> RGBA8 compute shader for sampling the imported planes.
///
/// BT.709 limited-range conversion, matching
/// `crates/nova-gpu-player/src/video.wgsl`.
#[cfg(windows)]
pub const NV12_TO_RGBA_WGSL: &str = include_str!("nv12_to_rgba.wgsl");

#[cfg(windows)]
#[derive(Debug)]
pub enum BridgeError {
    Win32(windows::core::Error),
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

#[cfg(windows)]
impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Win32(error) => write!(f, "D3D11/D3D12 call failed: {error}"),
            Self::Unsupported(reason) => write!(f, "unsupported bridge configuration: {reason}"),
            Self::InvalidDimensions => write!(f, "NV12 dimensions must be nonzero and even"),
            Self::InvalidInput(reason) => write!(f, "invalid bridge input: {reason}"),
            Self::OutOfOrder(reason) => write!(f, "cross-API ordering violation: {reason}"),
            Self::FrameInFlight => {
                write!(f, "a frame is already sampling the NV12 surface")
            }
        }
    }
}

#[cfg(windows)]
impl std::error::Error for BridgeError {}

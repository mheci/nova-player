//! Windows D3D11 (`NV12` / `P010`) -> DX12 `wgpu` zero-copy bridge.
//!
//! [`D3d11VideoSurface`] (and its backwards-compatible NV12 wrapper
//! [`D3d11Nv12Texture`]) owns or wraps a shareable 4:2:0 semi-planar surface
//! (`NV12` 8-bit or `P010` 10-bit) with arbitrary visible display dimensions
//! backed by a 64-pixel-aligned coded allocation, and exports an NT handle plus
//! a cross-API `ID3D11Fence`. [`import_surface`] (and [`import_nv12`]) opens
//! both on a DX12 `wgpu::Device` and wraps plane 0 (`R8Unorm` / `R16Unorm`) and
//! plane 1 (`Rg8Unorm` / `Rg16Unorm`) as sampled wgpu textures with zero CPU
//! pixel copies.
//!
//! Cross-API ordering is enforced by the type system and atomic [`FenceState`]:
//! [`D3d11VideoSurface::signal_decode_done`] publishes the decoder write,
//! [`VideoPlanes::wait_on_gpu`] makes the wgpu submission wait for it,
//! [`VideoFrame::release_to_decoder`] transitions the allocation back to
//! `COMMON`, submits and signals, and [`D3d11VideoSurface::wait_for_gpu`] gates
//! the decoder's next write.
//!
//! Non-Windows targets compile cleanly with cross-platform types, alignment/crop
//! math, shader constants, and stub surface/importer types returning
//! [`BridgeError::Unsupported`].

mod bridge;
mod fence_state;
mod types;

#[cfg(windows)]
mod d3d11;
#[cfg(windows)]
mod fence;
#[cfg(windows)]
mod import;

#[cfg(not(windows))]
mod stub;

pub use bridge::{
    BridgeStats, HwVideoBridge, ImportedVideoFrame, ZeroCopyFrameDescriptor, ZeroCopyFrameImporter,
};
pub use fence_state::FenceState;
pub use types::{
    pack_p010_sample, unpack_p010_sample, BridgeError, ColorRange, ColorSpace, Colorimetry,
    CropUvBounds, SurfaceDimensions, SurfacePixelFormat, TransferFunction, YuvShaderParams,
};

#[cfg(windows)]
pub use d3d11::{D3d11Nv12Texture, D3d11VideoSurface};
#[cfg(windows)]
pub use import::{import_nv12, import_surface, Nv12Frame, Nv12Planes, VideoFrame, VideoPlanes};

#[cfg(not(windows))]
pub use stub::{
    D3d11Nv12Texture, D3d11VideoSurface, Nv12Frame, Nv12Planes, VideoFrame, VideoPlanes,
};

/// Minimal NV12 -> RGBA8 compute shader for sampling the imported planes
/// (3-binding legacy interface, BT.709 limited-range, safely clamped to
/// `min(luma_dims, out_dims)`).
pub const NV12_TO_RGBA_WGSL: &str = include_str!("nv12_to_rgba.wgsl");

/// Unified NV12 / P010 -> RGBA8 compute shader with explicit visible crop
/// bounds (`display_width`, `display_height`) and configurable colorimetry
/// (BT.601 / BT.709 / BT.2020, SDR / PQ / HLG, limited / full range) via a
/// 32-byte [`YuvShaderParams`] uniform at `@group(0) @binding(3)`.
pub const YUV_TO_RGBA_WGSL: &str = include_str!("yuv_to_rgba.wgsl");

#![cfg_attr(not(windows), forbid(unsafe_code))]
#![cfg_attr(windows, deny(unsafe_code))]
//! Nova multi-renderer architecture: wgpu high-quality & fast paths, Windows 11
//! native Direct3D 11 `ID3D11VideoProcessor` / DXGI 1.6 Flip Model backend,
//! pure-CPU software fallback, high-quality WGSL scalers/colorimetry/EQ/dither,
//! and zero-allocation MPV-grade render telemetry.

pub mod d3d11_native;
pub mod display_timing;
pub mod gpu;
pub mod hq_surface;
pub mod offscreen;
pub mod post_process;
pub mod quality;
pub mod renderer;
pub mod schedule;
pub mod software;
pub mod synthetic;
pub mod telemetry;
pub mod video_surface;

#[cfg(test)]
mod multi_renderer_tests;
#[cfg(test)]
mod test_support;

pub use d3d11_native::{
    probe_d3d11_capabilities, D3D11Capabilities, D3D11NativeRenderer, D3D11VideoProcessorCaps,
    DxgiFlipModelInfo, DxgiSwapChainDescriptor,
};
pub use display_timing::{
    probe_displays, probe_primary_display, sdr_white_level_from_windows_raw, DisplayTimingInfo,
    PresentModePolicy, DEFAULT_SDR_WHITE_LEVEL_NITS, DXGI_PRESENT_ALLOW_TEARING_BITS,
    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING_BITS, WINDOWS_BASE_SDR_WHITE_NITS,
};
pub use hq_surface::HqVideoSurface;
pub use post_process::{
    CasConfig, CustomHookUniform, CustomShaderError, CustomShaderPass, CustomShaderValidation,
    DeinterlaceMode, PostProcessPass, ShaderChain,
};
pub use quality::{
    ColorMatrix, ColorRange, DebandConfig, DitherMode, HdrMode, QualityConfig, ScalerKind, VideoEq,
};
pub use renderer::{
    RendererCapabilities, RendererConfig, RendererFactory, RendererSwitcher, VideoRenderer,
    WgpuFastRenderer, WgpuHighQualityRenderer,
};
pub use schedule::{
    duration_stats, source_frame, summarize, DurationStats, PacingSummary, SourceFrame,
};
pub use software::SoftwareFallbackRenderer;
pub use telemetry::{PresentModeLabel, RenderTelemetry, RendererKind, TelemetryTracker};
pub use video_surface::{GpuVideoSurface, PoolStats, Yuv420pPlanes};

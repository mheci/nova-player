//! Native Windows 11 Direct3D 11 (`ID3D11VideoProcessor`) + DXGI 1.6 Flip Model
//! capability probe and presentation backend.
//!
//! All Win32 / D3D11 / DXGI COM calls live strictly inside `#[cfg(windows)] mod imp`
//! with documented `// SAFETY:` invariants on every `unsafe` block. Non-Windows
//! targets compile a zero-unsafe stub returning graceful capability unavailability.

use crate::gpu::RenderError;
use crate::quality::QualityConfig;
use crate::renderer::{RendererCapabilities, VideoRenderer};
use crate::telemetry::{RenderTelemetry, RendererKind};
use crate::video_surface::Yuv420pPlanes;

/// DXGI 1.6 Flip Model and display HDR10 capability snapshot.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DxgiFlipModelInfo {
    /// True when `DXGI_SWAP_EFFECT_FLIP_DISCARD` (Win10/11 Flip Model) is supported.
    pub supports_flip_discard: bool,
    /// True when `DXGI_FEATURE_PRESENT_ALLOW_TEARING` (VRR / FreeSync / G-Sync) is supported.
    pub supports_tearing: bool,
    /// True when at least one attached output reports HDR10 (`G2084_NONE_P2020`).
    pub supports_hdr10_output: bool,
    /// Peak output luminance reported by `IDXGIOutput6::GetDesc1`, or 0.0 if unknown.
    pub max_output_luminance_nits: f32,
    /// Primary DXGI adapter description.
    pub adapter_name: String,
    /// True if the probed device fell back to Microsoft WARP software rasterizer.
    pub is_warp: bool,
}

/// Hardware `ID3D11VideoProcessor` format and feature capabilities.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D11VideoProcessorCaps {
    pub available: bool,
    pub supports_nv12_input: bool,
    pub supports_p010_input: bool,
    pub supports_rgba8_output: bool,
    pub supports_bgra8_output: bool,
    pub supports_rgb10a2_output: bool,
    pub supports_bt2020_colorspace: bool,
    pub max_input_streams: u32,
}

/// Combined D3D11 VideoProcessor + DXGI 1.6 Flip Model probe result.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct D3D11Capabilities {
    pub available: bool,
    pub dxgi: DxgiFlipModelInfo,
    pub video_processor: D3D11VideoProcessorCaps,
    pub fallback_reason: Option<String>,
}

impl D3D11Capabilities {
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            available: false,
            dxgi: DxgiFlipModelInfo::default(),
            video_processor: D3D11VideoProcessorCaps::default(),
            fallback_reason: Some(reason.into()),
        }
    }

    pub fn to_renderer_capabilities(&self) -> RendererCapabilities {
        let name = if self.dxgi.adapter_name.is_empty() {
            "D3D11 Native VideoProcessor".into()
        } else if self.dxgi.is_warp {
            format!("D3D11 WARP VideoProcessor ({})", self.dxgi.adapter_name)
        } else {
            format!("D3D11 Native VideoProcessor ({})", self.dxgi.adapter_name)
        };
        RendererCapabilities {
            kind: RendererKind::D3D11Native,
            name,
            supports_hq_scalers: false,
            supports_hdr10_passthrough: self.dxgi.supports_hdr10_output
                && self.video_processor.supports_rgb10a2_output,
            supports_d3d11_video_processor: self.video_processor.available,
            supports_dxgi_flip_model: self.dxgi.supports_flip_discard,
            supports_tearing: self.dxgi.supports_tearing,
            supports_zero_copy_nv12: self.video_processor.supports_nv12_input,
            max_texture_dimension: 16_384,
        }
    }
}

/// Configuration descriptor for a Windows 11 DXGI 1.6 Flip Model swapchain
/// (`DXGI_SWAP_EFFECT_FLIP_DISCARD` + waitable frame latency object).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DxgiSwapChainDescriptor {
    pub width: u32,
    pub height: u32,
    pub buffer_count: u32,
    pub max_frame_latency: u32,
    pub allow_tearing: bool,
    pub hdr10_output: bool,
}

impl DxgiSwapChainDescriptor {
    pub fn for_window(
        width: u32,
        height: u32,
        caps: &D3D11Capabilities,
        want_tearing: bool,
    ) -> Self {
        Self {
            width: width.max(1),
            height: height.max(1),
            buffer_count: if want_tearing && caps.dxgi.supports_tearing {
                3
            } else {
                2
            },
            max_frame_latency: 1,
            allow_tearing: want_tearing && caps.dxgi.supports_tearing,
            hdr10_output: caps.dxgi.supports_hdr10_output
                && caps.video_processor.supports_rgb10a2_output,
        }
    }
}

/// Probe host Direct3D 11 VideoProcessor and DXGI 1.6 Flip Model capabilities.
/// Never panics; returns `available = false` with `fallback_reason` on failure.
pub fn probe_d3d11_capabilities() -> D3D11Capabilities {
    imp::probe_capabilities()
}

/// Native Windows 11 Direct3D 11 `ID3D11VideoProcessor` renderer.
pub struct D3D11NativeRenderer {
    inner: imp::NativeBackend,
}

impl D3D11NativeRenderer {
    /// Create a native D3D11 VideoProcessor renderer. Returns
    /// [`RenderError::UnsupportedBackend`] if D3D11 VideoProcessor is unavailable.
    pub fn new(
        width: u32,
        height: u32,
        quality: QualityConfig,
        allow_tearing: bool,
    ) -> Result<Self, RenderError> {
        let inner = imp::NativeBackend::new(width, height, quality, allow_tearing)?;
        Ok(Self { inner })
    }

    /// Detailed D3D11 / DXGI 1.6 capability snapshot probed for this device.
    pub fn d3d11_capabilities(&self) -> &D3D11Capabilities {
        self.inner.d3d11_capabilities()
    }

    /// Recommended DXGI 1.6 Flip Model swapchain descriptor for a window of
    /// `(width, height)`.
    pub fn swapchain_descriptor(
        &self,
        width: u32,
        height: u32,
        want_tearing: bool,
    ) -> DxgiSwapChainDescriptor {
        DxgiSwapChainDescriptor::for_window(width, height, self.d3d11_capabilities(), want_tearing)
    }
}

impl VideoRenderer for D3D11NativeRenderer {
    fn kind(&self) -> RendererKind {
        RendererKind::D3D11Native
    }

    fn capabilities(&self) -> &RendererCapabilities {
        self.inner.capabilities()
    }

    fn source_size(&self) -> (u32, u32) {
        self.inner.source_size()
    }

    fn resize_source(&mut self, width: u32, height: u32) -> Result<(), RenderError> {
        self.inner.resize_source(width, height)
    }

    fn upload_yuv420p(&mut self, frame: Yuv420pPlanes<'_>) -> Result<(), RenderError> {
        self.inner.upload_yuv420p(frame)
    }

    fn set_quality(&mut self, quality: QualityConfig) -> Result<(), RenderError> {
        self.inner.set_quality(quality)
    }

    fn quality(&self) -> QualityConfig {
        self.inner.quality()
    }

    fn render_wgpu(
        &mut self,
        _encoder: &mut wgpu::CommandEncoder,
        _target: &wgpu::TextureView,
        _target_width: u32,
        _target_height: u32,
    ) -> Result<(), RenderError> {
        Err(RenderError::UnsupportedBackend(
            "D3D11Native renders via ID3D11VideoProcessor/DXGI swapchain; use render_rgba or a DXGI swapchain".into(),
        ))
    }

    fn render_rgba(
        &mut self,
        target_width: u32,
        target_height: u32,
    ) -> Result<Vec<u8>, RenderError> {
        self.inner.render_rgba(target_width, target_height)
    }

    fn record_dropped_frame(&mut self) {
        self.inner.record_dropped_frame();
    }

    fn record_delayed_frame(&mut self) {
        self.inner.record_delayed_frame();
    }

    fn telemetry(&self) -> RenderTelemetry {
        self.inner.telemetry()
    }

    fn carry_telemetry_from(&mut self, prev: RenderTelemetry) {
        self.inner.carry_telemetry_from(prev);
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod imp {
    use std::ffi::c_void;
    use std::mem::ManuallyDrop;
    use std::time::{Duration, Instant};

    use windows::core::Interface;
    use windows::Win32::Foundation::{HMODULE, RECT};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
        ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
        ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
        ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ,
        D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
        D3D11_MAP_WRITE, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
        D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CAPS,
        D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
        D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT,
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
        D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
        DXGI_COLOR_SPACE_TYPE, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P2020,
        DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
        DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P2020, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601,
        DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_R10G10B10A2_UNORM,
        DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter, IDXGIDevice, IDXGIFactory4, IDXGIFactory5, IDXGIOutput6,
        DXGI_FEATURE_PRESENT_ALLOW_TEARING,
    };

    use super::{D3D11Capabilities, D3D11VideoProcessorCaps, DxgiFlipModelInfo};
    use crate::gpu::{plane_dimensions, validate_dimensions, PlaneDimensions, RenderError};
    use crate::hq_surface::validate_plane;
    use crate::offscreen::MAX_PIXELS;
    use crate::quality::{ColorMatrix, ColorRange, QualityConfig};
    use crate::renderer::RendererCapabilities;
    use crate::telemetry::{PresentModeLabel, RenderTelemetry, RendererKind, TelemetryTracker};
    use crate::video_surface::Yuv420pPlanes;

    const D3D11_MAX_DIM: u32 = 16_384;

    struct InputSurface {
        coded_width: u32,
        coded_height: u32,
        _staging: ID3D11Texture2D,
        staging_res: ID3D11Resource,
        _default_tex: ID3D11Texture2D,
        default_res: ID3D11Resource,
    }

    struct OutputPipeline {
        src_width: u32,
        src_height: u32,
        dst_width: u32,
        dst_height: u32,
        output_format: DXGI_FORMAT,
        _enumerator: ID3D11VideoProcessorEnumerator,
        processor: ID3D11VideoProcessor,
        input_view: ID3D11VideoProcessorInputView,
        _output_tex: ID3D11Texture2D,
        output_res: ID3D11Resource,
        output_view: ID3D11VideoProcessorOutputView,
        _staging_out: ID3D11Texture2D,
        staging_out_res: ID3D11Resource,
    }

    pub(super) struct NativeBackend {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        video_device: ID3D11VideoDevice,
        video_context: ID3D11VideoContext,
        video_context1: Option<ID3D11VideoContext1>,
        d3d11_caps: D3D11Capabilities,
        renderer_caps: RendererCapabilities,
        dims: PlaneDimensions,
        input: InputSurface,
        output: Option<OutputPipeline>,
        output_format: DXGI_FORMAT,
        quality: QualityConfig,
        has_upload: bool,
        telemetry: TelemetryTracker,
    }

    fn create_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext, bool), String> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;

        for (driver_type, is_warp) in [
            (D3D_DRIVER_TYPE_HARDWARE, false),
            (D3D_DRIVER_TYPE_WARP, true),
        ] {
            let mut device = None;
            let mut context = None;
            // SAFETY: All pointers are valid stack references; `None` adapter lets D3D11 select
            // the default adapter for the specified driver type. Output COM interfaces are
            // reference-counted and managed by `windows::core::Interface` RAII.
            let hr = unsafe {
                D3D11CreateDevice(
                    None::<&IDXGIAdapter>,
                    driver_type,
                    HMODULE::default(),
                    flags,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            };
            if hr.is_ok() {
                if let (Some(dev), Some(ctx)) = (device, context) {
                    return Ok((dev, ctx, is_warp));
                }
            }
        }
        Err("D3D11CreateDevice failed for both Hardware and WARP drivers".into())
    }

    fn probe_dxgi(device: &ID3D11Device, is_warp: bool) -> DxgiFlipModelInfo {
        let mut info = DxgiFlipModelInfo {
            is_warp,
            ..DxgiFlipModelInfo::default()
        };

        if let Ok(dxgi_dev) = device.cast::<IDXGIDevice>() {
            // SAFETY: `dxgi_dev` is a valid COM interface obtained from `ID3D11Device::cast`.
            if let Ok(adapter) = unsafe { dxgi_dev.GetAdapter() } {
                // SAFETY: `adapter` is a valid `IDXGIAdapter` COM pointer.
                if let Ok(desc) = unsafe { adapter.GetDesc() } {
                    let end = desc
                        .Description
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(desc.Description.len());
                    info.adapter_name = String::from_utf16_lossy(&desc.Description[..end]);
                }

                // Probe attached outputs for HDR10 (ST.2084 / BT.2020) support via IDXGIOutput6.
                let mut idx = 0u32;
                // SAFETY: `EnumOutputs` returns valid `IDXGIOutput` interfaces until DXGI_ERROR_NOT_FOUND.
                while let Ok(output) = unsafe { adapter.EnumOutputs(idx) } {
                    idx += 1;
                    if let Ok(output6) = output.cast::<IDXGIOutput6>() {
                        // SAFETY: `output6` is a valid `IDXGIOutput6` COM interface.
                        if let Ok(desc1) = unsafe { output6.GetDesc1() } {
                            if desc1.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
                                info.supports_hdr10_output = true;
                            }
                            if desc1.MaxLuminance > info.max_output_luminance_nits {
                                info.max_output_luminance_nits = desc1.MaxLuminance;
                            }
                        }
                    }
                }
            }
        }

        // Probe DXGI 1.4+ Flip Discard and DXGI 1.5+ Tearing support.
        // SAFETY: `CreateDXGIFactory1` has no pointer preconditions and returns an owned COM object.
        if let Ok(factory4) = unsafe { CreateDXGIFactory1::<IDXGIFactory4>() } {
            info.supports_flip_discard = true;
            if let Ok(factory5) = factory4.cast::<IDXGIFactory5>() {
                let mut allow_tearing: i32 = 0;
                // SAFETY: `allow_tearing` is a 4-byte `BOOL` matching `DXGI_FEATURE_PRESENT_ALLOW_TEARING`.
                let ok = unsafe {
                    factory5.CheckFeatureSupport(
                        DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                        (&mut allow_tearing as *mut i32).cast::<c_void>(),
                        std::mem::size_of::<i32>() as u32,
                    )
                };
                if ok.is_ok() && allow_tearing != 0 {
                    info.supports_tearing = true;
                }
            }
        }

        info
    }

    fn probe_video_processor(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<
        (
            ID3D11VideoDevice,
            ID3D11VideoContext,
            D3D11VideoProcessorCaps,
        ),
        String,
    > {
        let video_device = device
            .cast::<ID3D11VideoDevice>()
            .map_err(|e| format!("ID3D11VideoDevice unavailable: {e}"))?;
        let video_context = context
            .cast::<ID3D11VideoContext>()
            .map_err(|e| format!("ID3D11VideoContext unavailable: {e}"))?;

        let content_desc = make_content_desc(64, 64, 64, 64);
        // SAFETY: `video_device` is valid and `content_desc` is a fully initialized POD descriptor.
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content_desc) }
            .map_err(|e| format!("CreateVideoProcessorEnumerator failed: {e}"))?;

        let mut vp_caps = D3D11_VIDEO_PROCESSOR_CAPS::default();
        // SAFETY: `enumerator` is a valid COM interface; `vp_caps` is a valid mutable stack POD.
        unsafe { enumerator.GetVideoProcessorCaps(&mut vp_caps) }
            .map_err(|e| format!("GetVideoProcessorCaps failed: {e}"))?;

        let check_fmt = |fmt: DXGI_FORMAT| -> u32 {
            // SAFETY: `enumerator` is valid and `CheckVideoProcessorFormat` returns a support bitmask.
            unsafe { enumerator.CheckVideoProcessorFormat(fmt) }.unwrap_or(0)
        };
        let in_bit = D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32;
        let out_bit = D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32;

        let supports_nv12_input = (check_fmt(DXGI_FORMAT_NV12) & in_bit) != 0;
        let supports_p010_input = (check_fmt(DXGI_FORMAT_P010) & in_bit) != 0;
        let supports_rgba8_output = (check_fmt(DXGI_FORMAT_R8G8B8A8_UNORM) & out_bit) != 0;
        let supports_bgra8_output = (check_fmt(DXGI_FORMAT_B8G8R8A8_UNORM) & out_bit) != 0;
        let supports_rgb10a2_output = (check_fmt(DXGI_FORMAT_R10G10B10A2_UNORM) & out_bit) != 0;
        let supports_bt2020_colorspace = context.cast::<ID3D11VideoContext1>().is_ok();

        let caps = D3D11VideoProcessorCaps {
            available: supports_nv12_input && (supports_rgba8_output || supports_bgra8_output),
            supports_nv12_input,
            supports_p010_input,
            supports_rgba8_output,
            supports_bgra8_output,
            supports_rgb10a2_output,
            supports_bt2020_colorspace,
            max_input_streams: vp_caps.MaxInputStreams,
        };
        Ok((video_device, video_context, caps))
    }

    pub(super) fn probe_capabilities() -> D3D11Capabilities {
        let (device, context, is_warp) = match create_d3d11_device() {
            Ok(v) => v,
            Err(reason) => return D3D11Capabilities::unavailable(reason),
        };
        let dxgi = probe_dxgi(&device, is_warp);
        match probe_video_processor(&device, &context) {
            Ok((_, _, vp_caps)) => {
                let available = vp_caps.available;
                let fallback_reason = if available {
                    None
                } else {
                    Some(
                        "ID3D11VideoProcessor lacks NV12 input or RGBA8/BGRA8 output support"
                            .into(),
                    )
                };
                D3D11Capabilities {
                    available,
                    dxgi,
                    video_processor: vp_caps,
                    fallback_reason,
                }
            }
            Err(reason) => D3D11Capabilities {
                available: false,
                dxgi,
                video_processor: D3D11VideoProcessorCaps::default(),
                fallback_reason: Some(reason),
            },
        }
    }

    impl NativeBackend {
        pub(super) fn new(
            width: u32,
            height: u32,
            quality: QualityConfig,
            allow_tearing: bool,
        ) -> Result<Self, RenderError> {
            validate_d3d11_size(width, height)?;
            let (device, context, is_warp) =
                create_d3d11_device().map_err(RenderError::UnsupportedBackend)?;
            let dxgi = probe_dxgi(&device, is_warp);
            let (video_device, video_context, vp_caps) =
                probe_video_processor(&device, &context)
                    .map_err(RenderError::UnsupportedBackend)?;
            if !vp_caps.available {
                return Err(RenderError::UnsupportedBackend(
                    "ID3D11VideoProcessor lacks NV12 input or RGBA8/BGRA8 output support".into(),
                ));
            }
            let output_format = if vp_caps.supports_rgba8_output {
                DXGI_FORMAT_R8G8B8A8_UNORM
            } else {
                DXGI_FORMAT_B8G8R8A8_UNORM
            };
            let video_context1 = context.cast::<ID3D11VideoContext1>().ok();
            let d3d11_caps = D3D11Capabilities {
                available: true,
                dxgi: dxgi.clone(),
                video_processor: vp_caps,
                fallback_reason: None,
            };
            let renderer_caps = d3d11_caps.to_renderer_capabilities();

            let dims = plane_dimensions(width, height);
            let input = create_input_surface(&device, width, height)?;

            let present_mode = if allow_tearing && dxgi.supports_tearing {
                PresentModeLabel::DxgiFlipTearing
            } else if dxgi.supports_flip_discard {
                PresentModeLabel::DxgiFlipDiscard
            } else {
                PresentModeLabel::Fifo
            };
            let telemetry = TelemetryTracker::new(
                RendererKind::D3D11Native,
                quality,
                present_mode,
                width,
                height,
            );

            Ok(Self {
                device,
                context,
                video_device,
                video_context,
                video_context1,
                d3d11_caps,
                renderer_caps,
                dims,
                input,
                output: None,
                output_format,
                quality,
                has_upload: false,
                telemetry,
            })
        }

        pub(super) fn d3d11_capabilities(&self) -> &D3D11Capabilities {
            &self.d3d11_caps
        }

        pub(super) fn capabilities(&self) -> &RendererCapabilities {
            &self.renderer_caps
        }

        pub(super) fn source_size(&self) -> (u32, u32) {
            (self.dims.y_width, self.dims.y_height)
        }

        pub(super) fn resize_source(&mut self, width: u32, height: u32) -> Result<(), RenderError> {
            validate_d3d11_size(width, height)?;
            if width == self.dims.y_width && height == self.dims.y_height {
                return Ok(());
            }
            self.input = create_input_surface(&self.device, width, height)?;
            self.output = None;
            self.dims = plane_dimensions(width, height);
            self.has_upload = false;
            self.telemetry.set_source_size(width, height);
            self.telemetry.record_rebuild();
            Ok(())
        }

        pub(super) fn upload_yuv420p(
            &mut self,
            frame: Yuv420pPlanes<'_>,
        ) -> Result<(), RenderError> {
            let start = Instant::now();
            let dims = self.dims;
            validate_plane(frame.y, dims.y_width, dims.y_height, frame.y_stride, "luma")?;
            validate_plane(frame.u, dims.uv_width, dims.uv_height, frame.u_stride, "U")?;
            validate_plane(frame.v, dims.uv_width, dims.uv_height, frame.v_stride, "V")?;

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: `self.input.staging_res` is a `D3D11_USAGE_STAGING` NV12 texture with
            // `D3D11_CPU_ACCESS_WRITE`. Mapping subresource 0 grants exclusive CPU write access
            // until `Unmap` is called below.
            unsafe {
                self.context.Map(
                    &self.input.staging_res,
                    0,
                    D3D11_MAP_WRITE,
                    0,
                    Some(&mut mapped),
                )
            }
            .map_err(|e| RenderError::Other(format!("D3D11 Map NV12 staging failed: {e}")))?;

            let row_pitch = mapped.RowPitch as usize;
            let coded_w = self.input.coded_width as usize;
            let coded_h = self.input.coded_height as usize;
            let y_w = dims.y_width as usize;
            let y_h = dims.y_height as usize;
            let uv_w = dims.uv_width as usize;
            let uv_h = dims.uv_height as usize;
            let total_bytes = row_pitch * (coded_h + coded_h / 2);

            if row_pitch < coded_w || mapped.pData.is_null() {
                // SAFETY: Paired with successful `Map` above.
                unsafe { self.context.Unmap(&self.input.staging_res, 0) };
                return Err(RenderError::Other(
                    "D3D11 NV12 staging surface returned invalid pitch or null pointer".into(),
                ));
            }

            // SAFETY: `mapped.pData` points to at least `row_pitch * (coded_h + coded_h / 2)`
            // writable bytes for an NV12 staging texture (`coded_h` Y rows + `coded_h / 2` UV rows).
            let dst =
                unsafe { std::slice::from_raw_parts_mut(mapped.pData.cast::<u8>(), total_bytes) };

            for row in 0..coded_h {
                let src_row = row.min(y_h - 1);
                let src_slice = &frame.y[src_row * frame.y_stride..src_row * frame.y_stride + y_w];
                let dst_row = &mut dst[row * row_pitch..row * row_pitch + coded_w];
                dst_row[..y_w].copy_from_slice(src_slice);
                if coded_w > y_w {
                    dst_row[y_w..coded_w].fill(src_slice[y_w - 1]);
                }
            }

            let uv_base = coded_h * row_pitch;
            let coded_uv_h = coded_h / 2;
            for row in 0..coded_uv_h {
                let src_row = row.min(uv_h - 1);
                let u_row = &frame.u[src_row * frame.u_stride..src_row * frame.u_stride + uv_w];
                let v_row = &frame.v[src_row * frame.v_stride..src_row * frame.v_stride + uv_w];
                let dst_row =
                    &mut dst[uv_base + row * row_pitch..uv_base + row * row_pitch + coded_w];
                for col in 0..uv_w {
                    dst_row[col * 2] = u_row[col];
                    dst_row[col * 2 + 1] = v_row[col];
                }
            }

            // SAFETY: Paired with successful `Map` above; `dst` slice is no longer used.
            // `CopyResource` copies between matching NV12 textures owned by `self.device`.
            unsafe {
                self.context.Unmap(&self.input.staging_res, 0);
                self.context
                    .CopyResource(&self.input.default_res, &self.input.staging_res);
            }

            self.has_upload = true;
            self.telemetry.record_upload(start.elapsed());
            Ok(())
        }

        pub(super) fn set_quality(&mut self, quality: QualityConfig) -> Result<(), RenderError> {
            self.quality = quality;
            self.telemetry.apply_quality(quality);
            Ok(())
        }

        pub(super) fn quality(&self) -> QualityConfig {
            self.quality
        }

        pub(super) fn render_rgba(
            &mut self,
            target_width: u32,
            target_height: u32,
        ) -> Result<Vec<u8>, RenderError> {
            validate_d3d11_size(target_width, target_height)?;
            self.telemetry.set_target_size(target_width, target_height);

            if !self.has_upload {
                let mut out = vec![0u8; target_width as usize * target_height as usize * 4];
                for px in out.as_chunks_mut::<4>().0 {
                    px[3] = 255;
                }
                self.telemetry.record_render(Duration::ZERO);
                self.telemetry.record_present(Duration::ZERO);
                return Ok(out);
            }

            let render_start = Instant::now();
            self.ensure_output_pipeline(target_width, target_height)?;
            let out_pipe = self
                .output
                .as_ref()
                .ok_or_else(|| RenderError::Other("D3D11 output pipeline missing".into()))?;

            let src_rect = RECT {
                left: 0,
                top: 0,
                right: self.dims.y_width as i32,
                bottom: self.dims.y_height as i32,
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: target_width as i32,
                bottom: target_height as i32,
            };

            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: ManuallyDrop::new(Some(out_pipe.input_view.clone())),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            }];

            // SAFETY: All COM interfaces are valid for this call; `streams[0].pInputSurface` holds
            // a cloned COM reference that is explicitly dropped immediately after `VideoProcessorBlt`.
            let blt_res = unsafe {
                self.video_context.VideoProcessorSetStreamFrameFormat(
                    &out_pipe.processor,
                    0,
                    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                );
                self.video_context
                    .VideoProcessorSetStreamAutoProcessingMode(&out_pipe.processor, 0, false);
                self.video_context.VideoProcessorSetStreamSourceRect(
                    &out_pipe.processor,
                    0,
                    true,
                    Some(&src_rect),
                );
                self.video_context.VideoProcessorSetStreamDestRect(
                    &out_pipe.processor,
                    0,
                    true,
                    Some(&dst_rect),
                );
                self.video_context.VideoProcessorSetOutputTargetRect(
                    &out_pipe.processor,
                    true,
                    Some(&dst_rect),
                );

                if let Some(vc1) = &self.video_context1 {
                    let stream_cs =
                        dxgi_colorspace(self.quality.color_matrix, self.quality.color_range);
                    vc1.VideoProcessorSetStreamColorSpace1(&out_pipe.processor, 0, stream_cs);
                    vc1.VideoProcessorSetOutputColorSpace1(
                        &out_pipe.processor,
                        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                    );
                } else {
                    let mut cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE::default();
                    let mut bits = 0u32;
                    if self.quality.color_range == ColorRange::Full {
                        bits |= 1 << 4;
                    }
                    if self.quality.color_matrix != ColorMatrix::Bt601 {
                        bits |= 1 << 2;
                    }
                    cs._bitfield = bits;
                    self.video_context.VideoProcessorSetStreamColorSpace(
                        &out_pipe.processor,
                        0,
                        &cs,
                    );
                }

                let res = self.video_context.VideoProcessorBlt(
                    &out_pipe.processor,
                    &out_pipe.output_view,
                    0,
                    &streams,
                );
                ManuallyDrop::drop(&mut streams[0].pInputSurface);
                ManuallyDrop::drop(&mut streams[0].pInputSurfaceRight);
                res
            };
            blt_res.map_err(|e| RenderError::Other(format!("VideoProcessorBlt failed: {e}")))?;
            let render_elapsed = render_start.elapsed();

            let present_start = Instant::now();
            // SAFETY: Both `staging_out_res` and `output_res` are matching `target_width x target_height`
            // textures created on `self.device`.
            unsafe {
                self.context
                    .CopyResource(&out_pipe.staging_out_res, &out_pipe.output_res);
            }

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: `staging_out_res` is a `D3D11_USAGE_STAGING` texture with `D3D11_CPU_ACCESS_READ`.
            unsafe {
                self.context.Map(
                    &out_pipe.staging_out_res,
                    0,
                    D3D11_MAP_READ,
                    0,
                    Some(&mut mapped),
                )
            }
            .map_err(|e| RenderError::Other(format!("D3D11 Map output staging failed: {e}")))?;

            let row_pitch = mapped.RowPitch as usize;
            let row_bytes = target_width as usize * 4;
            if row_pitch < row_bytes || mapped.pData.is_null() {
                // SAFETY: Paired with successful `Map` above.
                unsafe { self.context.Unmap(&out_pipe.staging_out_res, 0) };
                return Err(RenderError::Other(
                    "D3D11 output staging surface returned invalid pitch or null pointer".into(),
                ));
            }

            let total_src = row_pitch * target_height as usize;
            // SAFETY: `mapped.pData` is valid for reading `row_pitch * target_height` bytes until `Unmap`.
            let src = unsafe { std::slice::from_raw_parts(mapped.pData.cast::<u8>(), total_src) };
            let mut rgba = Vec::with_capacity(row_bytes * target_height as usize);
            for row in 0..target_height as usize {
                rgba.extend_from_slice(&src[row * row_pitch..row * row_pitch + row_bytes]);
            }
            // SAFETY: Paired with successful `Map` above; `src` slice is no longer referenced.
            unsafe { self.context.Unmap(&out_pipe.staging_out_res, 0) };

            if out_pipe.output_format == DXGI_FORMAT_B8G8R8A8_UNORM {
                for px in rgba.as_chunks_mut::<4>().0 {
                    px.swap(0, 2);
                }
            }
            // Apply optional Video EQ on CPU when non-neutral (neutral is an instant no-op).
            if !self.quality.video_eq.is_neutral() {
                for px in rgba.as_chunks_mut::<4>().0 {
                    let rgb = [
                        f32::from(px[0]) / 255.0,
                        f32::from(px[1]) / 255.0,
                        f32::from(px[2]) / 255.0,
                    ];
                    let adjusted = self
                        .quality
                        .video_eq
                        .apply_rgb(rgb, self.quality.color_matrix);
                    px[0] = (adjusted[0] * 255.0).round() as u8;
                    px[1] = (adjusted[1] * 255.0).round() as u8;
                    px[2] = (adjusted[2] * 255.0).round() as u8;
                }
            }
            for px in rgba.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }

            self.telemetry.record_render(render_elapsed);
            self.telemetry.record_present(present_start.elapsed());
            Ok(rgba)
        }

        pub(super) fn record_dropped_frame(&mut self) {
            self.telemetry.record_dropped();
        }

        pub(super) fn record_delayed_frame(&mut self) {
            self.telemetry.record_delayed();
        }

        pub(super) fn telemetry(&self) -> RenderTelemetry {
            self.telemetry.snapshot()
        }

        pub(super) fn carry_telemetry_from(&mut self, prev: RenderTelemetry) {
            self.telemetry.carry_counters_from(prev);
        }

        fn ensure_output_pipeline(
            &mut self,
            dst_width: u32,
            dst_height: u32,
        ) -> Result<(), RenderError> {
            if self.output.as_ref().is_some_and(|p| {
                p.src_width == self.input.coded_width
                    && p.src_height == self.input.coded_height
                    && p.dst_width == dst_width
                    && p.dst_height == dst_height
            }) {
                return Ok(());
            }

            let content_desc = make_content_desc(
                self.input.coded_width,
                self.input.coded_height,
                dst_width,
                dst_height,
            );
            // SAFETY: `self.video_device` is valid and `content_desc` is fully initialized POD.
            let enumerator = unsafe {
                self.video_device
                    .CreateVideoProcessorEnumerator(&content_desc)
            }
            .map_err(|e| RenderError::Other(format!("CreateVideoProcessorEnumerator: {e}")))?;

            // SAFETY: `enumerator` is valid and rate conversion index 0 always exists when created.
            let processor = unsafe { self.video_device.CreateVideoProcessor(&enumerator, 0) }
                .map_err(|e| RenderError::Other(format!("CreateVideoProcessor: {e}")))?;

            let vpiv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut input_view: Option<ID3D11VideoProcessorInputView> = None;
            // SAFETY: `self.input.default_res` is a `D3D11_USAGE_DEFAULT` NV12 texture compatible
            // with `enumerator`; output view pointer is a valid stack slot.
            unsafe {
                self.video_device.CreateVideoProcessorInputView(
                    &self.input.default_res,
                    &enumerator,
                    &vpiv_desc,
                    Some(&mut input_view),
                )
            }
            .map_err(|e| RenderError::Other(format!("CreateVideoProcessorInputView: {e}")))?;
            let input_view =
                input_view.ok_or_else(|| RenderError::Other("D3D11 input view was null".into()))?;

            let out_desc = D3D11_TEXTURE2D_DESC {
                Width: dst_width,
                Height: dst_height,
                MipLevels: 1,
                ArraySize: 1,
                Format: self.output_format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut output_tex: Option<ID3D11Texture2D> = None;
            // SAFETY: `out_desc` is a valid texture descriptor; `output_tex` is a valid stack slot.
            unsafe {
                self.device
                    .CreateTexture2D(&out_desc, None, Some(&mut output_tex))
            }
            .map_err(|e| RenderError::Other(format!("CreateTexture2D output failed: {e}")))?;
            let output_tex = output_tex
                .ok_or_else(|| RenderError::Other("D3D11 output texture was null".into()))?;
            let output_res: ID3D11Resource = output_tex
                .cast()
                .map_err(|e| RenderError::Other(format!("cast output resource: {e}")))?;

            let vpov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut output_view: Option<ID3D11VideoProcessorOutputView> = None;
            // SAFETY: `output_res` has `D3D11_BIND_RENDER_TARGET` and matches `enumerator` format.
            unsafe {
                self.video_device.CreateVideoProcessorOutputView(
                    &output_res,
                    &enumerator,
                    &vpov_desc,
                    Some(&mut output_view),
                )
            }
            .map_err(|e| RenderError::Other(format!("CreateVideoProcessorOutputView: {e}")))?;
            let output_view = output_view
                .ok_or_else(|| RenderError::Other("D3D11 output view was null".into()))?;

            let staging_desc = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..out_desc
            };
            let mut staging_out: Option<ID3D11Texture2D> = None;
            // SAFETY: `staging_desc` is a valid staging texture descriptor.
            unsafe {
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut staging_out))
            }
            .map_err(|e| RenderError::Other(format!("CreateTexture2D staging out failed: {e}")))?;
            let staging_out = staging_out.ok_or_else(|| {
                RenderError::Other("D3D11 staging output texture was null".into())
            })?;
            let staging_out_res: ID3D11Resource = staging_out
                .cast()
                .map_err(|e| RenderError::Other(format!("cast staging out resource: {e}")))?;

            self.output = Some(OutputPipeline {
                src_width: self.input.coded_width,
                src_height: self.input.coded_height,
                dst_width,
                dst_height,
                output_format: self.output_format,
                _enumerator: enumerator,
                processor,
                input_view,
                _output_tex: output_tex,
                output_res,
                output_view,
                _staging_out: staging_out,
                staging_out_res,
            });
            Ok(())
        }
    }

    fn create_input_surface(
        device: &ID3D11Device,
        width: u32,
        height: u32,
    ) -> Result<InputSurface, RenderError> {
        // NV12 requires even coded dimensions; VideoProcessorSetStreamSourceRect crops
        // back to the exact visible `(width, height)`.
        let coded_width = width.div_ceil(2) * 2;
        let coded_height = height.div_ceil(2) * 2;

        let default_desc = D3D11_TEXTURE2D_DESC {
            Width: coded_width,
            Height: coded_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut default_tex: Option<ID3D11Texture2D> = None;
        // SAFETY: `default_desc` is a valid NV12 texture descriptor with even dimensions.
        unsafe { device.CreateTexture2D(&default_desc, None, Some(&mut default_tex)) }
            .map_err(|e| RenderError::Other(format!("CreateTexture2D NV12 default: {e}")))?;
        let default_tex = default_tex
            .ok_or_else(|| RenderError::Other("NV12 default texture was null".into()))?;
        let default_res: ID3D11Resource = default_tex
            .cast()
            .map_err(|e| RenderError::Other(format!("cast NV12 default resource: {e}")))?;

        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..default_desc
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        // SAFETY: `staging_desc` is a valid NV12 staging texture descriptor.
        unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
            .map_err(|e| RenderError::Other(format!("CreateTexture2D NV12 staging: {e}")))?;
        let staging =
            staging.ok_or_else(|| RenderError::Other("NV12 staging texture was null".into()))?;
        let staging_res: ID3D11Resource = staging
            .cast()
            .map_err(|e| RenderError::Other(format!("cast NV12 staging resource: {e}")))?;

        Ok(InputSurface {
            coded_width,
            coded_height,
            _staging: staging,
            staging_res,
            _default_tex: default_tex,
            default_res,
        })
    }

    fn make_content_desc(
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
    ) -> D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: src_w,
            InputHeight: src_h,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: dst_w,
            OutputHeight: dst_h,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        }
    }

    fn dxgi_colorspace(matrix: ColorMatrix, range: ColorRange) -> DXGI_COLOR_SPACE_TYPE {
        match (matrix, range) {
            (ColorMatrix::Bt601, ColorRange::Limited) => {
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601
            }
            (ColorMatrix::Bt601, ColorRange::Full) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
            (ColorMatrix::Bt709, ColorRange::Limited) => {
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
            }
            (ColorMatrix::Bt709, ColorRange::Full) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
            (ColorMatrix::Bt2020, ColorRange::Limited) => {
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P2020
            }
            (ColorMatrix::Bt2020, ColorRange::Full) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P2020,
        }
    }

    fn validate_d3d11_size(width: u32, height: u32) -> Result<(), RenderError> {
        validate_dimensions(width, height)?;
        if width > D3D11_MAX_DIM
            || height > D3D11_MAX_DIM
            || u64::from(width) * u64::from(height) > u64::from(MAX_PIXELS)
        {
            return Err(RenderError::InvalidPlane(
                "dimensions exceed D3D11 texture limit or allocation cap".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod imp {
    use super::D3D11Capabilities;
    use crate::gpu::RenderError;
    use crate::quality::QualityConfig;
    use crate::renderer::RendererCapabilities;
    use crate::telemetry::RenderTelemetry;
    use crate::video_surface::Yuv420pPlanes;

    pub(super) struct NativeBackend {
        _uninhabited: (),
    }

    pub(super) fn probe_capabilities() -> D3D11Capabilities {
        D3D11Capabilities::unavailable("D3D11Native backend is only available on Windows")
    }

    impl NativeBackend {
        pub(super) fn new(
            _width: u32,
            _height: u32,
            _quality: QualityConfig,
            _allow_tearing: bool,
        ) -> Result<Self, RenderError> {
            Err(RenderError::UnsupportedBackend(
                "D3D11Native backend is only available on Windows".into(),
            ))
        }

        pub(super) fn d3d11_capabilities(&self) -> &D3D11Capabilities {
            unreachable!("NativeBackend cannot be constructed on non-Windows")
        }

        pub(super) fn capabilities(&self) -> &RendererCapabilities {
            unreachable!("NativeBackend cannot be constructed on non-Windows")
        }

        pub(super) fn source_size(&self) -> (u32, u32) {
            unreachable!("NativeBackend cannot be constructed on non-Windows")
        }

        pub(super) fn resize_source(&mut self, _w: u32, _h: u32) -> Result<(), RenderError> {
            unreachable!("NativeBackend cannot be constructed on non-Windows")
        }

        pub(super) fn upload_yuv420p(&mut self, _f: Yuv420pPlanes<'_>) -> Result<(), RenderError> {
            unreachable!("NativeBackend cannot be constructed on non-Windows")
        }

        pub(super) fn set_quality(&mut self, _q: QualityConfig) -> Result<(), RenderError> {
            unreachable!("NativeBackend cannot be constructed on non-Windows")
        }

        pub(super) fn quality(&self) -> QualityConfig {
            unreachable!("NativeBackend cannot be constructed on non-Windows")
        }

        pub(super) fn render_rgba(&mut self, _w: u32, _h: u32) -> Result<Vec<u8>, RenderError> {
            unreachable!("NativeBackend cannot be constructed on non-Windows")
        }

        pub(super) fn record_dropped_frame(&mut self) {
            unreachable!("NativeBackend cannot be constructed on non-Windows")
        }

        pub(super) fn record_delayed_frame(&mut self) {
            unreachable!("NativeBackend cannot be constructed on non-Windows")
        }

        pub(super) fn telemetry(&self) -> RenderTelemetry {
            unreachable!("NativeBackend cannot be constructed on non-Windows")
        }

        pub(super) fn carry_telemetry_from(&mut self, _prev: RenderTelemetry) {
            unreachable!("NativeBackend cannot be constructed on non-Windows")
        }
    }
}

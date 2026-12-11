//! Multi-renderer abstraction (`VideoRenderer`), concrete wgpu backends
//! (`WgpuHighQualityRenderer`, `WgpuFastRenderer`), capability probing,
//! deterministic auto-selection (`RendererFactory`), and runtime hot-switch
//! controller (`RendererSwitcher`).

use std::time::{Duration, Instant};

use crate::d3d11_native::{probe_d3d11_capabilities, D3D11NativeRenderer};
use crate::gpu::{validate_dimensions, RenderError};
use crate::hq_surface::HqVideoSurface;
use crate::offscreen::{readback_buffer, MAX_PIXELS};
use crate::quality::QualityConfig;
use crate::software::SoftwareFallbackRenderer;
use crate::telemetry::{PresentModeLabel, RenderTelemetry, RendererKind, TelemetryTracker};
use crate::video_surface::{GpuVideoSurface, Yuv420pPlanes};

const COPY_ALIGNMENT: u32 = 256;

/// Capabilities advertised by a concrete renderer backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RendererCapabilities {
    pub kind: RendererKind,
    pub name: String,
    pub supports_hq_scalers: bool,
    pub supports_hdr10_passthrough: bool,
    pub supports_d3d11_video_processor: bool,
    pub supports_dxgi_flip_model: bool,
    pub supports_tearing: bool,
    pub supports_zero_copy_nv12: bool,
    pub max_texture_dimension: u32,
}

/// Configuration for creating or switching a [`VideoRenderer`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RendererConfig {
    /// Preferred backend (`RendererKind::Auto` probes and selects the best available).
    pub preferred: RendererKind,
    /// When true, automatically falls back along the priority chain if `preferred`
    /// is unavailable on this host.
    pub allow_fallback: bool,
    /// Video quality settings (scaler, colorimetry, Video EQ, deband, dither, HDR mode).
    pub quality: QualityConfig,
    /// Render target format for wgpu swapchain/surface passes (must be non-sRGB).
    pub target_format: wgpu::TextureFormat,
    /// Present mode label recorded in telemetry.
    pub present_mode: PresentModeLabel,
    /// Initial source video dimensions.
    pub width: u32,
    pub height: u32,
    /// Opt-in to DXGI 1.6 VRR tearing when using `D3D11Native`.
    pub allow_tearing: bool,
}

impl Default for RendererConfig {
    fn default() -> Self {
        Self {
            preferred: RendererKind::Auto,
            allow_fallback: true,
            quality: QualityConfig::high_quality(),
            target_format: wgpu::TextureFormat::Rgba8Unorm,
            present_mode: PresentModeLabel::Fifo,
            width: 1920,
            height: 1080,
            allow_tearing: false,
        }
    }
}

/// Unified multi-renderer interface implemented by `WgpuHighQualityRenderer`,
/// `WgpuFastRenderer`, `D3D11NativeRenderer`, and `SoftwareFallbackRenderer`.
pub trait VideoRenderer {
    /// Active concrete backend (never [`RendererKind::Auto`]).
    fn kind(&self) -> RendererKind;
    /// Probed capability metadata for this backend.
    fn capabilities(&self) -> &RendererCapabilities;
    /// Current source video dimensions `(width, height)`.
    fn source_size(&self) -> (u32, u32);
    /// Resize source plane storage (no-op if unchanged).
    fn resize_source(&mut self, width: u32, height: u32) -> Result<(), RenderError>;
    /// Upload an 8-bit planar YUV420p frame.
    fn upload_yuv420p(&mut self, frame: Yuv420pPlanes<'_>) -> Result<(), RenderError>;
    /// Update quality/colorimetry/EQ/scaler parameters live without recreating planes.
    fn set_quality(&mut self, quality: QualityConfig) -> Result<(), RenderError>;
    /// Currently active quality settings.
    fn quality(&self) -> QualityConfig;
    /// Record a zero-readback wgpu render pass into `target` (for wgpu backends).
    fn render_wgpu(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        target_width: u32,
        target_height: u32,
    ) -> Result<(), RenderError>;
    /// Render into a tightly packed RGBA8 buffer at `(target_width, target_height)`.
    /// Supported uniformly across every backend (wgpu, D3D11Native, SoftwareFallback).
    fn render_rgba(
        &mut self,
        target_width: u32,
        target_height: u32,
    ) -> Result<Vec<u8>, RenderError>;
    /// Account for a dropped frame reported by the presentation scheduler.
    fn record_dropped_frame(&mut self);
    /// Account for a delayed/mistimed frame reported by the presentation scheduler.
    fn record_delayed_frame(&mut self);
    /// Zero-allocation telemetry snapshot for the `Shift+I` HUD.
    fn telemetry(&self) -> RenderTelemetry;
    /// Carry cumulative telemetry counters across a backend hot-switch.
    fn carry_telemetry_from(&mut self, prev: RenderTelemetry);
}

/// High-quality wgpu shader renderer (`video_hq.wgsl`).
pub struct WgpuHighQualityRenderer {
    surface: HqVideoSurface,
    caps: RendererCapabilities,
    telemetry: TelemetryTracker,
}

impl WgpuHighQualityRenderer {
    /// Create a headless high-quality wgpu renderer from the default GPU adapter.
    pub fn new(config: RendererConfig) -> Result<Self, RenderError> {
        let (device, queue, adapter_name, max_dim) = request_headless_wgpu()?;
        Self::from_device(device, queue, adapter_name, max_dim, config)
    }

    /// Attach to an existing wgpu `Device` and `Queue` (zero extra GPU device).
    pub fn from_device(
        device: wgpu::Device,
        queue: wgpu::Queue,
        adapter_name: String,
        max_texture_dimension: u32,
        config: RendererConfig,
    ) -> Result<Self, RenderError> {
        let surface = HqVideoSurface::new(
            &device,
            &queue,
            config.width,
            config.height,
            config.target_format,
            config.quality,
        )?;
        let caps = RendererCapabilities {
            kind: RendererKind::WgpuHighQuality,
            name: format!("wgpu High-Quality ({adapter_name})"),
            supports_hq_scalers: true,
            supports_hdr10_passthrough: false,
            supports_d3d11_video_processor: false,
            supports_dxgi_flip_model: cfg!(windows),
            supports_tearing: false,
            supports_zero_copy_nv12: false,
            max_texture_dimension,
        };
        let telemetry = TelemetryTracker::new(
            RendererKind::WgpuHighQuality,
            config.quality,
            config.present_mode,
            config.width,
            config.height,
        );
        Ok(Self {
            surface,
            caps,
            telemetry,
        })
    }

    pub fn surface(&self) -> &HqVideoSurface {
        &self.surface
    }
}

impl VideoRenderer for WgpuHighQualityRenderer {
    fn kind(&self) -> RendererKind {
        RendererKind::WgpuHighQuality
    }

    fn capabilities(&self) -> &RendererCapabilities {
        &self.caps
    }

    fn source_size(&self) -> (u32, u32) {
        (self.surface.width(), self.surface.height())
    }

    fn resize_source(&mut self, width: u32, height: u32) -> Result<(), RenderError> {
        let prev_rebuilds = self.surface.stats().plane_rebuilds;
        self.surface.resize(width, height)?;
        self.telemetry.set_source_size(width, height);
        if self.surface.stats().plane_rebuilds > prev_rebuilds {
            self.telemetry.record_rebuild();
        }
        Ok(())
    }

    fn upload_yuv420p(&mut self, frame: Yuv420pPlanes<'_>) -> Result<(), RenderError> {
        let start = Instant::now();
        self.surface.upload(frame)?;
        self.telemetry.record_upload(start.elapsed());
        Ok(())
    }

    fn set_quality(&mut self, quality: QualityConfig) -> Result<(), RenderError> {
        self.surface.set_quality(quality);
        self.telemetry.apply_quality(quality);
        Ok(())
    }

    fn quality(&self) -> QualityConfig {
        self.surface.quality()
    }

    fn render_wgpu(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        target_width: u32,
        target_height: u32,
    ) -> Result<(), RenderError> {
        validate_dimensions(target_width, target_height)?;
        self.telemetry.set_target_size(target_width, target_height);
        let start = Instant::now();
        self.surface.render(encoder, target);
        self.telemetry.record_render(start.elapsed());
        self.telemetry.record_present(Duration::ZERO);
        Ok(())
    }

    fn render_rgba(
        &mut self,
        target_width: u32,
        target_height: u32,
    ) -> Result<Vec<u8>, RenderError> {
        self.telemetry.set_target_size(target_width, target_height);
        let start = Instant::now();
        let rgba = self.surface.render_rgba(target_width, target_height)?;
        let elapsed = start.elapsed();
        self.telemetry.record_render(elapsed);
        self.telemetry.record_present(Duration::ZERO);
        Ok(rgba)
    }

    fn record_dropped_frame(&mut self) {
        self.telemetry.record_dropped();
    }

    fn record_delayed_frame(&mut self) {
        self.telemetry.record_delayed();
    }

    fn telemetry(&self) -> RenderTelemetry {
        self.telemetry.snapshot()
    }

    fn carry_telemetry_from(&mut self, prev: RenderTelemetry) {
        self.telemetry.carry_counters_from(prev);
    }
}

/// Minimal-overhead wgpu bilinear renderer backed by [`GpuVideoSurface`].
pub struct WgpuFastRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    target_format: wgpu::TextureFormat,
    surface: GpuVideoSurface,
    quality: QualityConfig,
    caps: RendererCapabilities,
    telemetry: TelemetryTracker,
}

impl WgpuFastRenderer {
    pub fn new(config: RendererConfig) -> Result<Self, RenderError> {
        let (device, queue, adapter_name, max_dim) = request_headless_wgpu()?;
        Self::from_device(device, queue, adapter_name, max_dim, config)
    }

    pub fn from_device(
        device: wgpu::Device,
        queue: wgpu::Queue,
        adapter_name: String,
        max_texture_dimension: u32,
        config: RendererConfig,
    ) -> Result<Self, RenderError> {
        let surface = GpuVideoSurface::new(
            &device,
            &queue,
            config.width,
            config.height,
            config.target_format,
        )?;
        let quality = QualityConfig::fast();
        let caps = RendererCapabilities {
            kind: RendererKind::WgpuFast,
            name: format!("wgpu Fast Bilinear ({adapter_name})"),
            supports_hq_scalers: false,
            supports_hdr10_passthrough: false,
            supports_d3d11_video_processor: false,
            supports_dxgi_flip_model: cfg!(windows),
            supports_tearing: false,
            supports_zero_copy_nv12: false,
            max_texture_dimension,
        };
        let telemetry = TelemetryTracker::new(
            RendererKind::WgpuFast,
            quality,
            config.present_mode,
            config.width,
            config.height,
        );
        Ok(Self {
            device,
            queue,
            target_format: config.target_format,
            surface,
            quality,
            caps,
            telemetry,
        })
    }

    pub fn surface(&self) -> &GpuVideoSurface {
        &self.surface
    }
}

impl VideoRenderer for WgpuFastRenderer {
    fn kind(&self) -> RendererKind {
        RendererKind::WgpuFast
    }

    fn capabilities(&self) -> &RendererCapabilities {
        &self.caps
    }

    fn source_size(&self) -> (u32, u32) {
        (self.surface.width(), self.surface.height())
    }

    fn resize_source(&mut self, width: u32, height: u32) -> Result<(), RenderError> {
        let prev_rebuilds = self.surface.stats().plane_rebuilds;
        self.surface.resize(width, height)?;
        self.telemetry.set_source_size(width, height);
        if self.surface.stats().plane_rebuilds > prev_rebuilds {
            self.telemetry.record_rebuild();
        }
        Ok(())
    }

    fn upload_yuv420p(&mut self, frame: Yuv420pPlanes<'_>) -> Result<(), RenderError> {
        let start = Instant::now();
        self.surface.upload(frame)?;
        self.telemetry.record_upload(start.elapsed());
        Ok(())
    }

    fn set_quality(&mut self, _quality: QualityConfig) -> Result<(), RenderError> {
        // WgpuFast intentionally stays on its minimal-overhead BT.709 bilinear path.
        self.quality = QualityConfig::fast();
        self.telemetry.apply_quality(self.quality);
        Ok(())
    }

    fn quality(&self) -> QualityConfig {
        self.quality
    }

    fn render_wgpu(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        target_width: u32,
        target_height: u32,
    ) -> Result<(), RenderError> {
        validate_dimensions(target_width, target_height)?;
        self.telemetry.set_target_size(target_width, target_height);
        let start = Instant::now();
        self.surface.render(encoder, target);
        self.telemetry.record_render(start.elapsed());
        self.telemetry.record_present(Duration::ZERO);
        Ok(())
    }

    fn render_rgba(
        &mut self,
        target_width: u32,
        target_height: u32,
    ) -> Result<Vec<u8>, RenderError> {
        validate_dimensions(target_width, target_height)?;
        if u64::from(target_width) * u64::from(target_height) > u64::from(MAX_PIXELS) {
            return Err(RenderError::InvalidPlane(
                "dimensions exceed allocation cap".into(),
            ));
        }
        self.telemetry.set_target_size(target_width, target_height);
        let start = Instant::now();
        let target = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("wgpu-fast-offscreen-target"),
            size: wgpu::Extent3d {
                width: target_width,
                height: target_height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.target_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let row_bytes = target_width * 4;
        let padded = row_bytes.div_ceil(COPY_ALIGNMENT) * COPY_ALIGNMENT;
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wgpu-fast-offscreen-readback"),
            size: u64::from(padded) * u64::from(target_height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("wgpu-fast-offscreen"),
            });
        self.surface.render(&mut encoder, &view);
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(target_height),
                },
            },
            wgpu::Extent3d {
                width: target_width,
                height: target_height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit(Some(encoder.finish()));
        let mut rgba = readback_buffer(
            &self.device,
            &buffer,
            target_height as usize,
            row_bytes as usize,
            padded as usize,
        )?;
        if self.target_format == wgpu::TextureFormat::Bgra8Unorm {
            for pixel in rgba.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        self.telemetry.record_render(start.elapsed());
        self.telemetry.record_present(Duration::ZERO);
        Ok(rgba)
    }

    fn record_dropped_frame(&mut self) {
        self.telemetry.record_dropped();
    }

    fn record_delayed_frame(&mut self) {
        self.telemetry.record_delayed();
    }

    fn telemetry(&self) -> RenderTelemetry {
        self.telemetry.snapshot()
    }

    fn carry_telemetry_from(&mut self, prev: RenderTelemetry) {
        self.telemetry.carry_counters_from(prev);
    }
}

/// Probe, auto-select, and instantiate [`VideoRenderer`] backends.
pub struct RendererFactory;

impl RendererFactory {
    /// Probe all available concrete backends on this host without panicking.
    pub fn probe_all() -> Vec<RendererCapabilities> {
        let mut available = Vec::new();
        if let Some((name, max_dim)) = probe_wgpu_adapter() {
            available.push(RendererCapabilities {
                kind: RendererKind::WgpuHighQuality,
                name: format!("wgpu High-Quality ({name})"),
                supports_hq_scalers: true,
                supports_hdr10_passthrough: false,
                supports_d3d11_video_processor: false,
                supports_dxgi_flip_model: cfg!(windows),
                supports_tearing: false,
                supports_zero_copy_nv12: false,
                max_texture_dimension: max_dim,
            });
            available.push(RendererCapabilities {
                kind: RendererKind::WgpuFast,
                name: format!("wgpu Fast Bilinear ({name})"),
                supports_hq_scalers: false,
                supports_hdr10_passthrough: false,
                supports_d3d11_video_processor: false,
                supports_dxgi_flip_model: cfg!(windows),
                supports_tearing: false,
                supports_zero_copy_nv12: false,
                max_texture_dimension: max_dim,
            });
        }
        let d3d11 = probe_d3d11_capabilities();
        if d3d11.available {
            available.push(d3d11.to_renderer_capabilities());
        }
        available.push(SoftwareFallbackRenderer::static_capabilities());
        available
    }

    /// Deterministic pure selection logic given a preferred [`RendererKind`]
    /// and a list of available backend capabilities.
    pub fn select_kind(
        preferred: RendererKind,
        allow_fallback: bool,
        available: &[RendererCapabilities],
    ) -> Result<RendererKind, RenderError> {
        let has = |kind: RendererKind| available.iter().any(|c| c.kind == kind);

        if preferred != RendererKind::Auto {
            if has(preferred) {
                return Ok(preferred);
            }
            if !allow_fallback {
                return Err(RenderError::UnsupportedBackend(format!(
                    "requested backend '{}' is unavailable",
                    preferred.name()
                )));
            }
        }

        // Priority order for Auto and graceful fallback.
        const PRIORITY: [RendererKind; 4] = [
            RendererKind::WgpuHighQuality,
            RendererKind::D3D11Native,
            RendererKind::WgpuFast,
            RendererKind::SoftwareFallback,
        ];
        for kind in PRIORITY {
            if has(kind) {
                return Ok(kind);
            }
        }
        Err(RenderError::UnsupportedBackend(
            "no renderer backend is available".into(),
        ))
    }

    /// Instantiate a [`VideoRenderer`] from `config`, with graceful fallback
    /// when `config.allow_fallback` is true.
    pub fn create(config: RendererConfig) -> Result<Box<dyn VideoRenderer>, RenderError> {
        let order = candidate_order(config.preferred, config.allow_fallback);
        let mut last_err = None;
        for kind in order {
            match Self::create_exact(kind, config) {
                Ok(renderer) => return Ok(renderer),
                Err(err) => {
                    if !config.allow_fallback {
                        return Err(err);
                    }
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            RenderError::UnsupportedBackend("no renderer backend could be created".into())
        }))
    }

    /// Instantiate a wgpu renderer reusing an existing `Device` and `Queue`
    /// (for windowed hosts that already own a wgpu swapchain).
    pub fn create_with_wgpu_device(
        config: RendererConfig,
        device: wgpu::Device,
        queue: wgpu::Queue,
        adapter_name: String,
    ) -> Result<Box<dyn VideoRenderer>, RenderError> {
        let max_dim = device.limits().max_texture_dimension_2d;
        match config.preferred {
            RendererKind::Auto | RendererKind::WgpuHighQuality => Ok(Box::new(
                WgpuHighQualityRenderer::from_device(device, queue, adapter_name, max_dim, config)?,
            )),
            RendererKind::WgpuFast => Ok(Box::new(WgpuFastRenderer::from_device(
                device,
                queue,
                adapter_name,
                max_dim,
                config,
            )?)),
            other => Self::create(RendererConfig {
                preferred: other,
                ..config
            }),
        }
    }

    fn create_exact(
        kind: RendererKind,
        config: RendererConfig,
    ) -> Result<Box<dyn VideoRenderer>, RenderError> {
        match kind {
            RendererKind::Auto => Self::create_exact(RendererKind::WgpuHighQuality, config),
            RendererKind::WgpuHighQuality => Ok(Box::new(WgpuHighQualityRenderer::new(config)?)),
            RendererKind::WgpuFast => Ok(Box::new(WgpuFastRenderer::new(config)?)),
            RendererKind::D3D11Native => Ok(Box::new(D3D11NativeRenderer::new(
                config.width,
                config.height,
                config.quality,
                config.allow_tearing,
            )?)),
            RendererKind::SoftwareFallback => Ok(Box::new(SoftwareFallbackRenderer::new(
                config.width,
                config.height,
                config.quality,
            )?)),
        }
    }
}

/// Runtime hot-switch controller that owns the active [`VideoRenderer`] and
/// supports switching backends or updating [`QualityConfig`] mid-playback while
/// preserving cumulative telemetry counters.
pub struct RendererSwitcher {
    config: RendererConfig,
    active: Box<dyn VideoRenderer>,
}

impl RendererSwitcher {
    pub fn new(config: RendererConfig) -> Result<Self, RenderError> {
        let active = RendererFactory::create(config)?;
        Ok(Self { config, active })
    }

    pub fn active(&self) -> &dyn VideoRenderer {
        self.active.as_ref()
    }

    pub fn active_mut(&mut self) -> &mut dyn VideoRenderer {
        self.active.as_mut()
    }

    pub fn config(&self) -> RendererConfig {
        self.config
    }

    pub fn active_kind(&self) -> RendererKind {
        self.active.kind()
    }

    /// Hot-switch to another [`RendererKind`] at runtime, preserving source
    /// dimensions, quality config, and cumulative telemetry counters.
    pub fn switch_backend(&mut self, target: RendererKind) -> Result<RendererKind, RenderError> {
        if target.is_concrete() && target == self.active.kind() {
            return Ok(target);
        }
        let (width, height) = self.active.source_size();
        let prev_telemetry = self.active.telemetry();
        let next_config = RendererConfig {
            preferred: target,
            width,
            height,
            ..self.config
        };
        let mut next = RendererFactory::create(next_config)?;
        next.carry_telemetry_from(prev_telemetry);
        let new_kind = next.kind();
        self.config = next_config;
        self.active = next;
        Ok(new_kind)
    }

    /// Update quality settings live on the active renderer.
    pub fn set_quality(&mut self, quality: QualityConfig) -> Result<(), RenderError> {
        self.config.quality = quality;
        self.active.set_quality(quality)
    }

    /// Resize the source frame dimensions on the active renderer.
    pub fn resize_source(&mut self, width: u32, height: u32) -> Result<(), RenderError> {
        self.config.width = width;
        self.config.height = height;
        self.active.resize_source(width, height)
    }

    pub fn telemetry(&self) -> RenderTelemetry {
        self.active.telemetry()
    }
}

fn candidate_order(preferred: RendererKind, allow_fallback: bool) -> Vec<RendererKind> {
    const FALLBACK_CHAIN: [RendererKind; 4] = [
        RendererKind::WgpuHighQuality,
        RendererKind::D3D11Native,
        RendererKind::WgpuFast,
        RendererKind::SoftwareFallback,
    ];
    if preferred == RendererKind::Auto {
        return FALLBACK_CHAIN.to_vec();
    }
    if !allow_fallback {
        return vec![preferred];
    }
    let mut order = Vec::with_capacity(FALLBACK_CHAIN.len());
    order.push(preferred);
    for kind in FALLBACK_CHAIN {
        if kind != preferred {
            order.push(kind);
        }
    }
    order
}

fn probe_wgpu_adapter() -> Option<(String, u32)> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))
    .ok()?;
    let info = adapter.get_info();
    let max_dim = adapter.limits().max_texture_dimension_2d;
    Some((info.name, max_dim))
}

fn request_headless_wgpu() -> Result<(wgpu::Device, wgpu::Queue, String, u32), RenderError> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))
    .map_err(|_| RenderError::NoAdapter)?;
    let info = adapter.get_info();
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("nova-multi-renderer"),
        required_features: wgpu::Features::empty(),
        required_limits: wgpu::Limits::default(),
        ..Default::default()
    }))?;
    let max_dim = device.limits().max_texture_dimension_2d;
    Ok((device, queue, info.name, max_dim))
}

//! Surface-backed multi-renderer presenter built on `nova-render`
//! (`WgpuHighQualityRenderer`, `WgpuFastRenderer`, `D3D11NativeRenderer`,
//! `SoftwareFallbackRenderer`) with optional MPV-style `Shift+I` `egui`
//! telemetry HUD.
//!
//! The default `wgpu` paths (`WgpuHighQuality` / `WgpuFast`) upload YUV420p
//! planes directly through `Queue::write_texture` and draw on the GPU into the
//! acquired swapchain view with zero CPU conversion or readback.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nova_playback::VideoFrame;
use nova_render::video_surface::PoolStats;
use nova_render::{
    CasConfig, DeinterlaceMode, PresentModePolicy, QualityConfig, RenderTelemetry, RendererConfig,
    RendererFactory, RendererKind, ShaderChain, VideoRenderer, Yuv420pPlanes,
};
use nova_subtitle::SubtitleAtlasFrame;
use winit::dpi::PhysicalSize;
use winit::window::Window;

use crate::hud::{draw_hud, HudSnapshot};
use crate::subtitle_overlay::SubtitleOverlayPass;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuError(pub String);

impl std::fmt::Display for GpuError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GpuError {}

impl From<wgpu::CreateSurfaceError> for GpuError {
    fn from(value: wgpu::CreateSurfaceError) -> Self {
        Self(value.to_string())
    }
}

impl From<wgpu::RequestAdapterError> for GpuError {
    fn from(value: wgpu::RequestAdapterError) -> Self {
        Self(value.to_string())
    }
}

impl From<wgpu::RequestDeviceError> for GpuError {
    fn from(value: wgpu::RequestDeviceError) -> Self {
        Self(value.to_string())
    }
}

impl From<nova_render::gpu::RenderError> for GpuError {
    fn from(value: nova_render::gpu::RenderError) -> Self {
        Self(value.to_string())
    }
}

#[derive(Clone, Debug)]
pub struct RendererInfo {
    pub adapter: String,
    pub backend: String,
    pub driver: String,
    pub format: wgpu::TextureFormat,
    pub present_mode: wgpu::PresentMode,
    pub surface_size: PhysicalSize<u32>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FrameTiming {
    pub acquire: Duration,
    pub present: Duration,
    pub presented: bool,
}

/// Aspect-preserving destination rectangle in physical target pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Viewport {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Viewport {
    pub fn is_zero(&self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }

    pub fn fills(&self, width: u32, height: u32, tolerance: f32) -> bool {
        self.x.abs() <= tolerance
            && self.y.abs() <= tolerance
            && (self.width - width as f32).abs() <= tolerance
            && (self.height - height as f32).abs() <= tolerance
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoGeometry {
    pub target: (u32, u32),
    pub video: (u32, u32),
    pub viewport: Viewport,
    pub full: bool,
}

/// Fit `video` inside `target` without stretching.
fn fit_viewport(
    target_width: u32,
    target_height: u32,
    video_width: u32,
    video_height: u32,
) -> Viewport {
    if target_width == 0 || target_height == 0 {
        return Viewport::default();
    }
    if video_width == 0 || video_height == 0 {
        return Viewport {
            x: 0.0,
            y: 0.0,
            width: target_width as f32,
            height: target_height as f32,
        };
    }
    let target_aspect = f64::from(target_width) / f64::from(target_height);
    let video_aspect = f64::from(video_width) / f64::from(video_height);
    if video_aspect >= target_aspect {
        let height = (f64::from(target_width) / video_aspect).clamp(1.0, f64::from(target_height));
        Viewport {
            x: 0.0,
            y: ((f64::from(target_height) - height) / 2.0) as f32,
            width: target_width as f32,
            height: height as f32,
        }
    } else {
        let width = (f64::from(target_height) * video_aspect).clamp(1.0, f64::from(target_width));
        Viewport {
            x: ((f64::from(target_width) - width) / 2.0) as f32,
            y: 0.0,
            width: width as f32,
            height: target_height as f32,
        }
    }
}

/// Minimal GPU blit helper used only when a non-wgpu backend (`D3D11Native` or
/// `SoftwareFallback`) is selected at runtime so it still presents cleanly onto
/// the `wgpu` window swapchain.
struct RgbaBlitPass {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    texture: Option<(u32, u32, wgpu::Texture, wgpu::BindGroup)>,
}

impl RgbaBlitPass {
    fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nova-gpu-player-rgba-blit"),
            source: wgpu::ShaderSource::Wgsl(
                r#"
struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};
@vertex fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    let uv = vec2<f32>(f32((idx << 1u) & 2u), f32(idx & 2u));
    var out: VsOut;
    out.pos = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    out.uv = uv;
    return out;
}
@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_samp: sampler;
@fragment fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(src_tex, src_samp, in.uv);
}
"#
                .into(),
            ),
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rgba-blit-layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("rgba-blit-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("rgba-blit-pipeline-layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("rgba-blit-pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        Self {
            pipeline,
            bind_group_layout,
            sampler,
            texture: None,
        }
    }

    fn upload_and_draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        size: (u32, u32),
        rgba: &[u8],
    ) {
        let (width, height) = size;
        let needs_new = self
            .texture
            .as_ref()
            .is_none_or(|(w, h, _, _)| *w != width || *h != height);
        if needs_new {
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("rgba-blit-tex"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("rgba-blit-bg"),
                layout: &self.bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                ],
            });
            self.texture = Some((width, height, tex, bg));
        }
        let (_, _, tex, bg) = self.texture.as_ref().expect("blit texture created");
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("rgba-blit-pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, bg, &[]);
        pass.draw(0..3, 0..1);
    }
}

/// Creation options for [`SurfaceRenderer::with_options`].
#[derive(Clone, Debug)]
pub struct SurfaceOptions {
    pub preferred_renderer: RendererKind,
    pub quality: QualityConfig,
    pub present_policy: PresentModePolicy,
    pub supports_vrr_tearing: bool,
    pub cas_sharpness: f32,
    pub deinterlace: DeinterlaceMode,
    pub custom_shaders: Vec<String>,
}

impl Default for SurfaceOptions {
    fn default() -> Self {
        Self {
            preferred_renderer: RendererKind::Auto,
            quality: QualityConfig::high_quality(),
            present_policy: PresentModePolicy::VSync,
            supports_vrr_tearing: false,
            cas_sharpness: 0.0,
            deinterlace: DeinterlaceMode::Off,
            custom_shaders: Vec::new(),
        }
    }
}

/// Surface-backed multi-renderer presenter with WGSL post-processing chain,
/// GPU subtitle overlay, and integrated `egui` `Shift+I` HUD.
pub struct SurfaceRenderer {
    instance: wgpu::Instance,
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    renderer: Box<dyn VideoRenderer>,
    renderer_config: RendererConfig,
    rgba_blit: RgbaBlitPass,
    shader_chain: ShaderChain,
    custom_shader_count: usize,
    post_intermediate: Option<(u32, u32, wgpu::Texture, wgpu::TextureView)>,
    subtitle_overlay: SubtitleOverlayPass,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    egui_renderer: egui_wgpu::Renderer,
    info: RendererInfo,
    frames_uploaded: u64,
    needs_reconfigure: bool,
    device_lost: Arc<AtomicBool>,
}

impl SurfaceRenderer {
    /// Create a presenter using `RendererKind::Auto` and high-quality defaults.
    pub fn new(window: Arc<Window>) -> Result<Self, GpuError> {
        Self::with_config(window, RendererKind::Auto, QualityConfig::high_quality())
    }

    /// Create a presenter configured with an explicit [`RendererKind`] and
    /// [`QualityConfig`].
    pub fn with_config(
        window: Arc<Window>,
        preferred_renderer: RendererKind,
        quality: QualityConfig,
    ) -> Result<Self, GpuError> {
        Self::with_options(
            window,
            SurfaceOptions {
                preferred_renderer,
                quality,
                ..SurfaceOptions::default()
            },
        )
    }

    /// Create a presenter configured with full Wave 4 options (present policy,
    /// VRR tearing support, CAS sharpening, deinterlacing, and custom WGSL hooks).
    pub fn with_options(window: Arc<Window>, options: SurfaceOptions) -> Result<Self, GpuError> {
        let size = window.inner_size();
        let instance = wgpu::Instance::new(
            wgpu::InstanceDescriptor::new_with_display_handle_from_env(Box::new(window.clone())),
        );
        let surface = instance.create_surface(window.clone())?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            ..Default::default()
        }))?;
        let adapter_info = adapter.get_info();
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("nova-gpu-player"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                ..Default::default()
            }))?;
        let device_lost = Arc::new(AtomicBool::new(false));
        let flag = device_lost.clone();
        device.set_device_lost_callback(move |_reason, message| {
            eprintln!("nova-gpu-player: device lost: {message}");
            flag.store(true, Ordering::SeqCst);
        });

        let capabilities = surface.get_capabilities(&adapter);
        let format = capabilities
            .formats
            .iter()
            .copied()
            .find(|format| *format == wgpu::TextureFormat::Bgra8Unorm)
            .or_else(|| {
                capabilities
                    .formats
                    .iter()
                    .copied()
                    .find(|format| *format == wgpu::TextureFormat::Rgba8Unorm)
            })
            .ok_or_else(|| GpuError("surface reports no 8-bit unorm format".into()))?;
        let present_mode = options
            .present_policy
            .select_wgpu_present_mode(&capabilities.present_modes, options.supports_vrr_tearing);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode,
            desired_maximum_frame_latency: 1,
            alpha_mode: capabilities
                .alpha_modes
                .first()
                .copied()
                .unwrap_or(wgpu::CompositeAlphaMode::Auto),
            view_formats: vec![],
        };
        surface.configure(&device, &config);

        let renderer_config = RendererConfig {
            preferred: options.preferred_renderer,
            allow_fallback: true,
            quality: options.quality,
            target_format: format,
            present_mode: options
                .present_policy
                .to_telemetry_label(present_mode, cfg!(windows)),
            width: 2,
            height: 2,
            allow_tearing: options
                .present_policy
                .allow_tearing(options.supports_vrr_tearing),
        };
        let mut renderer = RendererFactory::create_with_wgpu_device(
            renderer_config,
            device.clone(),
            queue.clone(),
            adapter_info.name.clone(),
        )?;
        renderer.upload_yuv420p(Yuv420pPlanes {
            y: &[16, 16, 16, 16],
            u: &[128],
            v: &[128],
            y_stride: 2,
            u_stride: 1,
            v_stride: 1,
        })?;

        let mut shader_chain = ShaderChain::new(&device, &queue, format)?;
        shader_chain.set_deinterlace(options.deinterlace);
        shader_chain.set_cas(CasConfig::new(options.cas_sharpness));
        let mut custom_shader_count = 0usize;
        for shader_path in &options.custom_shaders {
            shader_chain
                .add_custom_wgsl_file(shader_path)
                .map_err(|err| GpuError(format!("custom shader '{shader_path}': {err}")))?;
            custom_shader_count += 1;
        }

        let rgba_blit = RgbaBlitPass::new(&device, format);
        let subtitle_overlay = SubtitleOverlayPass::new(&device, format);
        let egui_ctx = egui::Context::default();
        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            window.theme(),
            None,
        );
        let egui_renderer =
            egui_wgpu::Renderer::new(&device, format, egui_wgpu::RendererOptions::default());

        let info = RendererInfo {
            adapter: adapter_info.name,
            backend: format!("{:?}", adapter_info.backend),
            driver: format!("{} {}", adapter_info.driver, adapter_info.driver_info)
                .trim()
                .to_owned(),
            format,
            present_mode,
            surface_size: PhysicalSize::new(config.width, config.height),
        };
        Ok(Self {
            instance,
            window,
            surface,
            device,
            queue,
            config,
            renderer,
            renderer_config,
            rgba_blit,
            shader_chain,
            custom_shader_count,
            post_intermediate: None,
            subtitle_overlay,
            egui_ctx,
            egui_state,
            egui_renderer,
            info,
            frames_uploaded: 0,
            needs_reconfigure: false,
            device_lost,
        })
    }

    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    pub fn set_cas_sharpness(&mut self, sharpness: f32) {
        self.shader_chain.set_cas(CasConfig::new(sharpness));
    }

    pub fn set_deinterlace(&mut self, mode: DeinterlaceMode) {
        self.shader_chain.set_deinterlace(mode);
    }

    pub fn add_custom_shader_file(&mut self, path: impl AsRef<Path>) -> Result<(), GpuError> {
        self.shader_chain
            .add_custom_wgsl_file(path)
            .map_err(|err| GpuError(err.to_string()))?;
        self.custom_shader_count += 1;
        Ok(())
    }

    pub fn custom_shader_count(&self) -> usize {
        self.custom_shader_count
    }

    pub fn info(&self) -> &RendererInfo {
        &self.info
    }

    pub fn active_renderer_kind(&self) -> RendererKind {
        self.renderer.kind()
    }

    pub fn quality(&self) -> QualityConfig {
        self.renderer.quality()
    }

    /// Update quality settings (`ScalerKind`, `VideoEq`, `DitherMode`,
    /// `DebandConfig`, colorimetry) live without recreating swapchain planes.
    pub fn set_quality(&mut self, quality: QualityConfig) -> Result<(), GpuError> {
        self.renderer_config.quality = quality;
        self.renderer.set_quality(quality)?;
        Ok(())
    }

    /// Hot-switch the active [`VideoRenderer`] backend at runtime while
    /// preserving cumulative telemetry counters and source dimensions.
    pub fn switch_renderer(&mut self, kind: RendererKind) -> Result<RendererKind, GpuError> {
        let (width, height) = self.renderer.source_size();
        let prev = self.renderer.telemetry();
        let next_config = RendererConfig {
            preferred: kind,
            width,
            height,
            ..self.renderer_config
        };
        let mut next = RendererFactory::create_with_wgpu_device(
            next_config,
            self.device.clone(),
            self.queue.clone(),
            self.info.adapter.clone(),
        )?;
        next.carry_telemetry_from(prev);
        let active_kind = next.kind();
        self.renderer_config = next_config;
        self.renderer = next;
        Ok(active_kind)
    }

    /// Zero-allocation live telemetry snapshot from the active renderer.
    pub fn telemetry(&self) -> RenderTelemetry {
        self.renderer.telemetry()
    }

    /// Persistent video-surface counters (for backwards compatibility).
    pub fn video_stats(&self) -> PoolStats {
        let t = self.renderer.telemetry();
        let (w, h) = self.renderer.source_size();
        let y_bytes = u64::from(w) * u64::from(h);
        let uv_bytes = u64::from(w.div_ceil(2)) * u64::from(h.div_ceil(2)) * 2;
        PoolStats {
            plane_rebuilds: t.rebuilds.max(1),
            frames_uploaded: self.frames_uploaded,
            plane_texture_bytes: y_bytes + uv_bytes,
            uv_buffer_bytes: uv_bytes,
        }
    }

    /// Current aspect-fit geometry for the surface and decoded source.
    pub fn video_geometry(&self) -> VideoGeometry {
        let target = (self.config.width, self.config.height);
        let video = self.renderer.source_size();
        let viewport = fit_viewport(target.0, target.1, video.0, video.1);
        VideoGeometry {
            target,
            video,
            viewport,
            full: viewport.fills(target.0, target.1, 0.5),
        }
    }

    pub fn is_device_lost(&self) -> bool {
        self.device_lost.load(Ordering::SeqCst)
    }

    pub fn resize(&mut self, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 {
            return;
        }
        self.config.width = size.width;
        self.config.height = size.height;
        self.surface.configure(&self.device, &self.config);
        self.info.surface_size = size;
        self.needs_reconfigure = false;
    }

    pub fn upload_frame(&mut self, frame: &VideoFrame) -> Result<(), GpuError> {
        let width =
            u32::try_from(frame.width).map_err(|_| GpuError("frame width overflows u32".into()))?;
        let height = u32::try_from(frame.height)
            .map_err(|_| GpuError("frame height overflows u32".into()))?;
        if self.renderer.source_size() != (width, height) {
            self.renderer.resize_source(width, height)?;
        }
        self.renderer.upload_yuv420p(Yuv420pPlanes {
            y: &frame.y,
            u: &frame.u,
            v: &frame.v,
            y_stride: frame.stride,
            u_stride: frame.width / 2,
            v_stride: frame.width / 2,
        })?;
        self.frames_uploaded += 1;
        Ok(())
    }

    /// Render one frame without an overlay (backwards-compatible entry point).
    pub fn render(&mut self) -> Result<FrameTiming, GpuError> {
        self.render_with_overlays(None, None)
    }

    /// Render one frame and optionally composite the MPV-style `Shift+I` `egui`
    /// telemetry HUD on top in the same submission.
    pub fn render_with_hud(&mut self, hud: Option<&HudSnapshot>) -> Result<FrameTiming, GpuError> {
        self.render_with_overlays(None, hud)
    }

    /// Render one frame through the active renderer + optional WGSL
    /// [`ShaderChain`] post-processing passes + GPU alpha-blended
    /// [`SubtitleAtlasFrame`] overlay + optional `Shift+I` `egui` HUD in one
    /// GPU command submission.
    pub fn render_with_overlays(
        &mut self,
        subtitle: Option<&SubtitleAtlasFrame>,
        hud: Option<&HudSnapshot>,
    ) -> Result<FrameTiming, GpuError> {
        if self.is_device_lost() {
            return Err(GpuError("device lost".into()));
        }
        if self.needs_reconfigure {
            self.surface.configure(&self.device, &self.config);
            self.needs_reconfigure = false;
        }

        let egui_pass = hud.map(|snapshot| {
            let raw_input = self.egui_state.take_egui_input(&self.window);
            let full_output = self
                .egui_ctx
                .run_pass(raw_input, |ctx| draw_hud(ctx, snapshot));
            self.egui_state
                .handle_platform_output(&self.window, full_output.platform_output);
            let paint_jobs = self
                .egui_ctx
                .tessellate(full_output.shapes, full_output.pixels_per_point);
            for (id, deltas) in &full_output.textures_delta.set {
                for delta in deltas {
                    self.egui_renderer
                        .update_texture(&self.device, &self.queue, *id, delta);
                }
            }
            for id in &full_output.textures_delta.free {
                self.egui_renderer.free_texture(id);
            }
            let screen = egui_wgpu::ScreenDescriptor {
                size_in_pixels: [self.config.width, self.config.height],
                pixels_per_point: full_output.pixels_per_point,
            };
            (paint_jobs, screen)
        });

        let acquire_start = Instant::now();
        let acquired = self.surface.get_current_texture();
        let acquire = acquire_start.elapsed();
        let surface_texture = match acquired {
            wgpu::CurrentSurfaceTexture::Success(texture) => texture,
            wgpu::CurrentSurfaceTexture::Suboptimal(texture) => {
                self.needs_reconfigure = true;
                texture
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(FrameTiming {
                    acquire,
                    present: Duration::ZERO,
                    presented: false,
                });
            }
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.config);
                return Ok(FrameTiming {
                    acquire,
                    present: Duration::ZERO,
                    presented: false,
                });
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                self.surface = self.instance.create_surface(self.window.clone())?;
                self.surface.configure(&self.device, &self.config);
                return Ok(FrameTiming {
                    acquire,
                    present: Duration::ZERO,
                    presented: false,
                });
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                return Err(GpuError("surface acquisition failed validation".into()));
            }
        };

        let view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame"),
            });

        let target_w = self.config.width.max(1);
        let target_h = self.config.height.max(1);
        let run_post_chain = self.shader_chain.active_pass_count() > 0;
        if run_post_chain {
            self.ensure_post_intermediate(target_w, target_h);
        }
        let video_target = if run_post_chain {
            &self
                .post_intermediate
                .as_ref()
                .expect("post intermediate allocated")
                .3
        } else {
            &view
        };

        match self
            .renderer
            .render_wgpu(&mut encoder, video_target, target_w, target_h)
        {
            Ok(()) => {}
            Err(nova_render::gpu::RenderError::UnsupportedBackend(_)) => {
                // Non-wgpu backend (D3D11Native or SoftwareFallback): render via
                // backend and upload the output image into the swapchain blit pass.
                let rgba = self.renderer.render_rgba(target_w, target_h)?;
                self.rgba_blit.upload_and_draw(
                    &self.device,
                    &self.queue,
                    &mut encoder,
                    video_target,
                    (target_w, target_h),
                    &rgba,
                );
            }
            Err(error) => return Err(error.into()),
        }

        if run_post_chain {
            let src_view = &self
                .post_intermediate
                .as_ref()
                .expect("post intermediate allocated")
                .3;
            self.shader_chain
                .execute(&mut encoder, src_view, &view, target_w, target_h)?;
        }

        if let Some(sub_frame) = subtitle {
            self.subtitle_overlay
                .draw(&self.device, &self.queue, &mut encoder, &view, sub_frame);
        }

        let mut user_commands = Vec::new();
        if let Some((paint_jobs, screen)) = egui_pass {
            user_commands = self.egui_renderer.update_buffers(
                &self.device,
                &self.queue,
                &mut encoder,
                &paint_jobs,
                &screen,
            );
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("nova-shift-i-hud"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                })
                .forget_lifetime();
            self.egui_renderer.render(&mut pass, &paint_jobs, &screen);
        }
        drop(view);

        let present_start = Instant::now();
        user_commands.push(encoder.finish());
        self.queue.submit(user_commands);
        self.queue.present(surface_texture);
        let present = present_start.elapsed();
        Ok(FrameTiming {
            acquire,
            present,
            presented: true,
        })
    }

    fn ensure_post_intermediate(&mut self, width: u32, height: u32) {
        if self
            .post_intermediate
            .as_ref()
            .is_some_and(|(w, h, _, _)| *w == width && *h == height)
        {
            return;
        }
        let tex = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("nova-gpu-player-post-src"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.config.format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        self.post_intermediate = Some((width, height, tex, view));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: f32, expected: f32) -> bool {
        (actual - expected).abs() < 1e-4
    }

    #[test]
    fn aspect_fit_letterboxes_16_9_in_4_3() {
        let viewport = fit_viewport(1024, 768, 1920, 1080);
        assert!(close(viewport.x, 0.0));
        assert!(close(viewport.y, 96.0));
        assert!(close(viewport.width, 1024.0));
        assert!(close(viewport.height, 576.0));
        assert!(!viewport.fills(1024, 768, 0.5));
    }

    #[test]
    fn aspect_fit_pillarboxes_4_3_in_16_9() {
        let viewport = fit_viewport(1920, 1080, 1024, 768);
        assert!(close(viewport.x, 240.0));
        assert!(close(viewport.y, 0.0));
        assert!(close(viewport.width, 1440.0));
        assert!(close(viewport.height, 1080.0));
        assert!(!viewport.fills(1920, 1080, 0.5));
    }

    #[test]
    fn aspect_fit_same_aspect_uses_the_full_window() {
        let viewport = fit_viewport(1280, 720, 1920, 1080);
        assert!(viewport.fills(1280, 720, 0.5));
        let exact = fit_viewport(1920, 1080, 1920, 1080);
        assert!(exact.fills(1920, 1080, 0.5));

        let square = fit_viewport(1000, 1000, 1920, 1080);
        assert!(close(square.x, 0.0));
        assert!(close(square.y, 218.75));
        assert!(close(square.width, 1000.0));
        assert!(close(square.height, 562.5));
        assert!(!square.fills(1000, 1000, 0.5));
    }

    #[test]
    fn aspect_fit_handles_zero_and_odd_dimensions() {
        assert!(fit_viewport(0, 0, 1920, 1080).is_zero());
        assert!(fit_viewport(1920, 0, 1920, 1080).is_zero());

        let zero_video = fit_viewport(100, 100, 0, 1080);
        assert!(zero_video.fills(100, 100, 0.5));

        let odd = fit_viewport(100, 100, 5, 3);
        assert!(close(odd.x, 0.0));
        assert!(close(odd.y, 20.0));
        assert!(close(odd.width, 100.0));
        assert!(close(odd.height, 60.0));

        let odd_target = fit_viewport(7, 5, 1920, 1080);
        assert!(odd_target.x >= 0.0 && odd_target.y >= 0.0);
        assert!(odd_target.x + odd_target.width <= 7.0 + 1e-4);
        assert!(odd_target.y + odd_target.height <= 5.0 + 1e-4);
    }
}

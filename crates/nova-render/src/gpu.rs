//! wgpu surface, YUV textures, WGSL blend pipeline and egui overlay.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytemuck::{Pod, Zeroable};
use winit::dpi::PhysicalSize;
use winit::event::WindowEvent;
use winit::window::Window;

use crate::schedule::PacingSummary;
use crate::synthetic;

pub type RendererResult<T> = Result<T, RenderError>;

/// Stop after this many consecutive recovery attempts without a successful
/// present, so a permanently lost surface exits instead of spinning.
const MAX_RECOVERIES: u32 = 3;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct BlendUniform {
    factor: f32,
    _pad: [f32; 3],
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FrameTiming {
    pub acquire: Duration,
    pub present: Duration,
    pub presented: bool,
}

#[derive(Clone, Debug)]
pub struct RendererInfo {
    pub adapter: String,
    pub backend: String,
    pub driver: String,
    pub format: wgpu::TextureFormat,
    pub present_mode: wgpu::PresentMode,
    pub available_present_modes: Vec<wgpu::PresentMode>,
    pub surface_size: PhysicalSize<u32>,
}

/// Errors produced by the renderer spike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderError {
    /// A surface dimension was zero.
    ZeroSize { width: u32, height: u32 },
    /// The surface could not be recovered by reconfiguring or recreating it.
    SurfaceLost,
    /// The device was lost; the process must exit cleanly.
    DeviceLost,
    /// Surface acquisition failed validation.
    Validation,
    /// The requested present mode is not supported by the surface.
    UnsupportedPresentMode,
    /// The target format would apply an sRGB transfer on top of the shader's
    /// gamma-encoded BT.709 output.
    UnsupportedTargetFormat(wgpu::TextureFormat),
    /// The surface reported no supported formats.
    NoFormats,
    /// No GPU adapter was available for a surface-free device.
    NoAdapter,
    /// Plane sizes, strides or dimensions are invalid for offscreen rendering.
    InvalidPlane(String),
    /// The requested renderer backend is unavailable or unsupported on this host.
    UnsupportedBackend(String),
    /// A backend error that does not have a dedicated variant.
    Other(String),
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ZeroSize { width, height } => {
                write!(f, "surface size must be non-zero, got {width}x{height}")
            }
            Self::SurfaceLost => write!(f, "surface could not be recovered"),
            Self::DeviceLost => write!(f, "device lost"),
            Self::Validation => write!(f, "surface acquisition failed validation"),
            Self::UnsupportedPresentMode => write!(f, "unsupported present mode"),
            Self::UnsupportedTargetFormat(format) => write!(
                f,
                "unsupported target format {format:?}: the shader writes gamma-encoded BT.709 values, use a non-sRGB format"
            ),
            Self::NoFormats => write!(f, "surface reports no supported formats"),
            Self::NoAdapter => write!(f, "no GPU adapter is available"),
            Self::InvalidPlane(message) => write!(f, "invalid YUV plane: {message}"),
            Self::UnsupportedBackend(message) => write!(f, "unsupported renderer backend: {message}"),
            Self::Other(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for RenderError {}

impl From<wgpu::CreateSurfaceError> for RenderError {
    fn from(value: wgpu::CreateSurfaceError) -> Self {
        RenderError::Other(value.to_string())
    }
}

impl From<wgpu::RequestAdapterError> for RenderError {
    fn from(value: wgpu::RequestAdapterError) -> Self {
        RenderError::Other(value.to_string())
    }
}

impl From<wgpu::RequestDeviceError> for RenderError {
    fn from(value: wgpu::RequestDeviceError) -> Self {
        RenderError::Other(value.to_string())
    }
}

/// Pure-CPU state for the present pump. Keeps the loop testable without a GPU
/// or a window: occlusion stops the pump, timeouts back off with a real wait.
#[derive(Clone, Copy, Debug, Default)]
pub struct OcclusionState {
    occluded: bool,
    consecutive_timeouts: u32,
    last_backoff: Duration,
}

impl OcclusionState {
    pub fn is_occluded(&self) -> bool {
        self.occluded
    }

    pub fn set_occluded(&mut self, occluded: bool) {
        self.occluded = occluded;
        if !occluded {
            self.reset();
        }
    }

    /// Record a timeout and return a bounded backoff of 16..256 ms.
    pub fn on_timeout(&mut self) -> Duration {
        self.consecutive_timeouts = self.consecutive_timeouts.saturating_add(1);
        let shift = self.consecutive_timeouts.saturating_sub(1).min(4);
        let delay = Duration::from_millis(16u64 << shift);
        self.last_backoff = delay;
        delay
    }

    pub fn consecutive_timeouts(&self) -> u32 {
        self.consecutive_timeouts
    }

    pub fn last_backoff(&self) -> Duration {
        self.last_backoff
    }

    pub fn reset(&mut self) {
        self.consecutive_timeouts = 0;
        self.last_backoff = Duration::ZERO;
    }
}

/// The acquisition outcomes the pump has to handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceStatus {
    Success,
    Suboptimal,
    Timeout,
    Occluded,
    Outdated,
    Lost,
    Validation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceAction {
    Present,
    Skip,
    Reconfigure,
    RecreateSurface,
    Fatal,
}

/// wgpu 30: `Outdated` needs a reconfigure, `Lost` needs a new surface unless
/// the device itself is gone, in which case the caller must exit.
pub fn recovery_action(status: SurfaceStatus, device_lost: bool) -> SurfaceAction {
    if device_lost {
        return SurfaceAction::Fatal;
    }
    match status {
        SurfaceStatus::Success | SurfaceStatus::Suboptimal => SurfaceAction::Present,
        SurfaceStatus::Timeout | SurfaceStatus::Occluded => SurfaceAction::Skip,
        SurfaceStatus::Outdated => SurfaceAction::Reconfigure,
        SurfaceStatus::Lost => SurfaceAction::RecreateSurface,
        SurfaceStatus::Validation => SurfaceAction::Fatal,
    }
}

/// Chroma size with ceiling division, so odd luma sizes cover the whole frame.
pub fn chroma_dimension(value: u32) -> u32 {
    value.div_ceil(2).max(1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaneDimensions {
    pub y_width: u32,
    pub y_height: u32,
    pub uv_width: u32,
    pub uv_height: u32,
}

pub fn plane_dimensions(width: u32, height: u32) -> PlaneDimensions {
    PlaneDimensions {
        y_width: width,
        y_height: height,
        uv_width: chroma_dimension(width),
        uv_height: chroma_dimension(height),
    }
}

/// Odd dimensions are supported via `div_ceil`; only zero-sized surfaces are
/// rejected.
pub fn validate_dimensions(width: u32, height: u32) -> Result<(), RenderError> {
    if width == 0 || height == 0 {
        return Err(RenderError::ZeroSize { width, height });
    }
    Ok(())
}

pub struct OverlayStats {
    pub elapsed: Duration,
    pub fps: f64,
    pub summary: PacingSummary,
    pub blend: f32,
    pub source_index: u64,
    pub present_mode: &'static str,
    pub refresh_hz: f64,
    pub adapter: String,
}

pub struct Renderer {
    instance: wgpu::Instance,
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    bind_group: wgpu::BindGroup,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniform: wgpu::Buffer,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    egui_renderer: egui_wgpu::Renderer,
    info: RendererInfo,
    needs_reconfigure: bool,
    planes: [wgpu::Texture; 3],
    occlusion: OcclusionState,
    device_lost: Arc<AtomicBool>,
    recovery_attempts: u32,
}

impl Renderer {
    pub fn new(window: Arc<Window>, present_mode: wgpu::PresentMode) -> RendererResult<Self> {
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
                label: Some("nova-render"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                ..Default::default()
            }))?;
        let device_lost = Arc::new(AtomicBool::new(false));
        let device_lost_flag = device_lost.clone();
        device.set_device_lost_callback(move |_reason, message| {
            eprintln!("nova-render: device lost: {message}");
            device_lost_flag.store(true, Ordering::SeqCst);
        });

        let capabilities = surface.get_capabilities(&adapter);
        if capabilities.formats.is_empty() {
            return Err(RenderError::NoFormats);
        }
        if !capabilities.present_modes.contains(&present_mode) {
            return Err(RenderError::UnsupportedPresentMode);
        }

        // Gamma-space target: the shader outputs BT.709-encoded RGB and egui's
        // renderer also expects a non-sRGB target.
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
            .unwrap_or(capabilities.formats[0]);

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

        let planes = build_planes(&device, &queue, config.width, config.height)?;

        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("blend-uniform"),
            size: std::mem::size_of::<BlendUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("yuv-blend"),
            entries: &[
                texture_entry(0),
                texture_entry(1),
                texture_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("yuv-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let bind_group = make_bind_group(&device, &planes, &uniform, &bind_group_layout, &sampler);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("yuv-blend"),
            source: wgpu::ShaderSource::Wgsl(include_str!("video.wgsl").into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("yuv-blend"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("yuv-blend"),
            layout: Some(&pipeline_layout),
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
                    format,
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

        let egui_ctx = egui::Context::default();
        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            None,
            Some(device.limits().max_texture_dimension_2d as usize),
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
            available_present_modes: capabilities.present_modes.clone(),
            surface_size: PhysicalSize::new(config.width, config.height),
        };

        Ok(Self {
            instance,
            window,
            surface,
            device,
            queue,
            config,
            pipeline,
            bind_group,
            bind_group_layout,
            sampler,
            uniform,
            egui_ctx,
            egui_state,
            egui_renderer,
            info,
            needs_reconfigure: false,
            planes,
            occlusion: OcclusionState::default(),
            device_lost,
            recovery_attempts: 0,
        })
    }

    pub fn info(&self) -> &RendererInfo {
        &self.info
    }

    pub fn on_window_event(&mut self, window: &Window, event: &WindowEvent) {
        let _ = self.egui_state.on_window_event(window, event);
        if let WindowEvent::Occluded(occluded) = event {
            self.occlusion.set_occluded(*occluded);
        }
    }

    /// Resize the surface and recreate the YUV planes and bind group so the
    /// shader never samples textures from the old size.
    pub fn resize(&mut self, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 {
            return;
        }
        self.config.width = size.width;
        self.config.height = size.height;
        self.surface.configure(&self.device, &self.config);
        self.info.surface_size = size;
        let Ok(planes) = build_planes(&self.device, &self.queue, size.width, size.height) else {
            return;
        };
        self.bind_group = make_bind_group(
            &self.device,
            &planes,
            &self.uniform,
            &self.bind_group_layout,
            &self.sampler,
        );
        self.planes = planes;
        self.needs_reconfigure = false;
    }

    pub fn is_occluded(&self) -> bool {
        self.occlusion.is_occluded()
    }

    pub fn last_backoff(&self) -> Duration {
        self.occlusion.last_backoff()
    }

    pub fn is_device_lost(&self) -> bool {
        self.device_lost.load(Ordering::SeqCst)
    }

    /// Reconfigure or recreate the surface. Repeated failures surface as an
    /// error so the pump can exit instead of spinning.
    fn recover(&mut self, status: SurfaceStatus) -> RendererResult<()> {
        match recovery_action(status, self.is_device_lost()) {
            SurfaceAction::Present | SurfaceAction::Skip => Ok(()),
            SurfaceAction::Fatal => Err(RenderError::DeviceLost),
            SurfaceAction::Reconfigure | SurfaceAction::RecreateSurface => {
                self.recovery_attempts += 1;
                if self.recovery_attempts > MAX_RECOVERIES {
                    return Err(RenderError::SurfaceLost);
                }
                if status == SurfaceStatus::Lost {
                    // wgpu 30 requires a new surface handle after `Lost`.
                    self.surface = self.instance.create_surface(self.window.clone())?;
                }
                self.surface.configure(&self.device, &self.config);
                self.needs_reconfigure = false;
                Ok(())
            }
        }
    }

    /// Render one frame and present it. `acquire` and `present` cover the two
    /// calls the probe cares about; `presented` is false when the surface asked
    /// us to skip (timeout, occluded, outdated, lost).
    pub fn render(
        &mut self,
        window: &Window,
        blend: f32,
        overlay: &OverlayStats,
    ) -> RendererResult<FrameTiming> {
        if self.is_device_lost() {
            return Err(RenderError::DeviceLost);
        }
        if self.needs_reconfigure {
            self.surface.configure(&self.device, &self.config);
            self.needs_reconfigure = false;
        }

        self.queue.write_buffer(
            &self.uniform,
            0,
            bytemuck::bytes_of(&BlendUniform {
                factor: blend.clamp(0.0, 1.0),
                _pad: [0.0; 3],
            }),
        );

        let raw_input = self.egui_state.take_egui_input(window);
        let full_output = self
            .egui_ctx
            .run_pass(raw_input, |ctx| draw_overlay(ctx, overlay));
        self.egui_state
            .handle_platform_output(window, full_output.platform_output);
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

        let acquire_start = Instant::now();
        let acquired = self.surface.get_current_texture();
        let acquire = acquire_start.elapsed();
        let surface_texture = match acquired {
            wgpu::CurrentSurfaceTexture::Success(texture) => texture,
            wgpu::CurrentSurfaceTexture::Suboptimal(texture) => {
                self.needs_reconfigure = true;
                texture
            }
            wgpu::CurrentSurfaceTexture::Timeout => {
                self.occlusion.on_timeout();
                return Ok(skipped_frame(acquire));
            }
            wgpu::CurrentSurfaceTexture::Occluded => {
                self.occlusion.set_occluded(true);
                return Ok(skipped_frame(acquire));
            }
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.recover(SurfaceStatus::Outdated)?;
                return Ok(skipped_frame(acquire));
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                self.recover(SurfaceStatus::Lost)?;
                return Ok(skipped_frame(acquire));
            }
            wgpu::CurrentSurfaceTexture::Validation => return Err(RenderError::Validation),
        };
        self.occlusion.reset();
        self.recovery_attempts = 0;

        let view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame"),
            });
        let user_commands = self.egui_renderer.update_buffers(
            &self.device,
            &self.queue,
            &mut encoder,
            &paint_jobs,
            &screen,
        );

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("video"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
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
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("egui"),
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
        let mut commands = user_commands;
        commands.push(encoder.finish());
        self.queue.submit(commands);
        self.queue.present(surface_texture);
        let present = present_start.elapsed();

        Ok(FrameTiming {
            acquire,
            present,
            presented: true,
        })
    }
}

fn skipped_frame(acquire: Duration) -> FrameTiming {
    FrameTiming {
        acquire,
        present: Duration::ZERO,
        presented: false,
    }
}

pub(crate) fn texture_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2Array,
            multisampled: false,
        },
        count: None,
    }
}

fn build_planes(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    width: u32,
    height: u32,
) -> RendererResult<[wgpu::Texture; 3]> {
    validate_dimensions(width, height)?;
    let dims = plane_dimensions(width, height);
    let frames = [
        synthetic::synthetic_frame(dims.y_width, dims.y_height, 0),
        synthetic::synthetic_frame(dims.y_width, dims.y_height, 1),
    ];
    let y_texture = create_plane_texture(device, "y-plane", dims.y_width, dims.y_height);
    let u_texture = create_plane_texture(device, "u-plane", dims.uv_width, dims.uv_height);
    let v_texture = create_plane_texture(device, "v-plane", dims.uv_width, dims.uv_height);
    for (layer, frame) in frames.iter().enumerate() {
        upload_plane(
            queue,
            &y_texture,
            &frame.y,
            dims.y_width,
            dims.y_height,
            layer as u32,
        );
        upload_plane(
            queue,
            &u_texture,
            &frame.u,
            dims.uv_width,
            dims.uv_height,
            layer as u32,
        );
        upload_plane(
            queue,
            &v_texture,
            &frame.v,
            dims.uv_width,
            dims.uv_height,
            layer as u32,
        );
    }
    Ok([y_texture, u_texture, v_texture])
}

fn make_bind_group(
    device: &wgpu::Device,
    planes: &[wgpu::Texture; 3],
    uniform: &wgpu::Buffer,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
) -> wgpu::BindGroup {
    let y_view = plane_view(&planes[0]);
    let u_view = plane_view(&planes[1]);
    let v_view = plane_view(&planes[2]);
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("yuv-blend"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&y_view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&u_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(&v_view),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: uniform.as_entire_binding(),
            },
        ],
    })
}

fn create_plane_texture(
    device: &wgpu::Device,
    label: &'static str,
    width: u32,
    height: u32,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 2,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn plane_view(texture: &wgpu::Texture) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..Default::default()
    })
}

fn upload_plane(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    data: &[u8],
    width: u32,
    height: u32,
    layer: u32,
) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d {
                x: 0,
                y: 0,
                z: layer,
            },
            aspect: wgpu::TextureAspect::All,
        },
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

fn draw_overlay(ctx: &egui::Context, stats: &OverlayStats) {
    egui::Window::new("Nova render probe")
        .anchor(egui::Align2::LEFT_TOP, egui::vec2(12.0, 12.0))
        .resizable(false)
        .collapsible(false)
        .show(ctx, |ui| {
            ui.monospace(format!(
                "present {}   display {:.3} Hz",
                stats.present_mode, stats.refresh_hz
            ));
            ui.monospace(format!(
                "source 24 fps   frame {}   blend {:.3}",
                stats.source_index, stats.blend
            ));
            ui.monospace(format!(
                "elapsed {:.2} s   fps {:.1}",
                stats.elapsed.as_secs_f64(),
                stats.fps
            ));
            ui.monospace(format!(
                "p50 {:.3} ms   p99 {:.3} ms",
                millis(stats.summary.p50),
                millis(stats.summary.p99)
            ));
            ui.monospace(format!(
                "late {}   dropped {}",
                stats.summary.late_frames, stats.summary.dropped_frames
            ));
            ui.monospace(&stats.adapter);
        });
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unoccluding_resets_backoff_so_pump_resumes() {
        let mut state = OcclusionState::default();
        state.set_occluded(true);
        assert!(state.is_occluded());
        state.on_timeout();
        state.set_occluded(false);
        assert!(!state.is_occluded());
        assert_eq!(state.last_backoff(), Duration::ZERO);
        assert_eq!(state.consecutive_timeouts(), 0);
    }

    #[test]
    fn timeout_backoff_is_bounded_and_grows() {
        let mut state = OcclusionState::default();
        let delays: Vec<_> = (0..8).map(|_| state.on_timeout()).collect();
        assert_eq!(delays[0], Duration::from_millis(16));
        assert_eq!(delays[1], Duration::from_millis(32));
        assert_eq!(delays[3], Duration::from_millis(128));
        assert!(delays.iter().all(|d| *d >= Duration::from_millis(16)));
        assert!(delays.iter().all(|d| *d <= Duration::from_millis(256)));
        assert_eq!(state.consecutive_timeouts(), 8);
        state.reset();
        assert_eq!(state.last_backoff(), Duration::ZERO);
    }

    #[test]
    fn lost_and_outdated_recover_and_lost_device_is_fatal() {
        assert_eq!(
            recovery_action(SurfaceStatus::Outdated, false),
            SurfaceAction::Reconfigure
        );
        assert_eq!(
            recovery_action(SurfaceStatus::Lost, false),
            SurfaceAction::RecreateSurface
        );
        assert_eq!(
            recovery_action(SurfaceStatus::Lost, true),
            SurfaceAction::Fatal
        );
        assert_eq!(
            recovery_action(SurfaceStatus::Occluded, false),
            SurfaceAction::Skip
        );
        assert_eq!(
            recovery_action(SurfaceStatus::Timeout, false),
            SurfaceAction::Skip
        );
        assert_eq!(
            recovery_action(SurfaceStatus::Validation, false),
            SurfaceAction::Fatal
        );
    }

    #[test]
    fn resize_geometry_uses_div_ceil() {
        let odd = plane_dimensions(5, 5);
        assert_eq!(
            odd,
            PlaneDimensions {
                y_width: 5,
                y_height: 5,
                uv_width: 3,
                uv_height: 3,
            }
        );
        assert_eq!(
            plane_dimensions(1920, 1080),
            PlaneDimensions {
                y_width: 1920,
                y_height: 1080,
                uv_width: 960,
                uv_height: 540,
            }
        );
        assert_eq!(chroma_dimension(1), 1);
    }

    #[test]
    fn validate_dimensions_rejects_zero_but_allows_odd() {
        assert!(validate_dimensions(4, 4).is_ok());
        assert!(validate_dimensions(5, 4).is_ok());
        assert_eq!(
            validate_dimensions(0, 4),
            Err(RenderError::ZeroSize {
                width: 0,
                height: 4
            })
        );
    }
}

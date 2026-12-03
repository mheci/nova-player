//! wgpu surface, YUV textures, WGSL blend pipeline and egui overlay.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bytemuck::{Pod, Zeroable};
use winit::dpi::PhysicalSize;
use winit::event::WindowEvent;
use winit::window::Window;

use crate::schedule::PacingSummary;
use crate::synthetic;

pub type RendererResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn error(message: &'static str) -> Box<dyn std::error::Error + Send + Sync> {
    std::io::Error::other(message).into()
}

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
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    bind_group: wgpu::BindGroup,
    uniform: wgpu::Buffer,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    egui_renderer: egui_wgpu::Renderer,
    info: RendererInfo,
    needs_reconfigure: bool,
    _planes: [wgpu::Texture; 3],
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

        let capabilities = surface.get_capabilities(&adapter);
        if capabilities.formats.is_empty() {
            return Err(error("surface reports no supported formats"));
        }
        if !capabilities.present_modes.contains(&present_mode) {
            return Err(std::io::Error::other(format!(
                "present mode {present_mode:?} unsupported; available: {:?}",
                capabilities.present_modes
            ))
            .into());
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

        let frames = [
            synthetic::synthetic_frame(config.width, config.height, 0),
            synthetic::synthetic_frame(config.width, config.height, 1),
        ];
        let y_texture = create_plane_texture(&device, "y-plane", config.width, config.height);
        let u_texture =
            create_plane_texture(&device, "u-plane", config.width / 2, config.height / 2);
        let v_texture =
            create_plane_texture(&device, "v-plane", config.width / 2, config.height / 2);
        for (layer, frame) in frames.iter().enumerate() {
            upload_plane(
                &queue,
                &y_texture,
                &frame.y,
                frame.width,
                frame.height,
                layer as u32,
            );
            upload_plane(
                &queue,
                &u_texture,
                &frame.u,
                frame.width / 2,
                frame.height / 2,
                layer as u32,
            );
            upload_plane(
                &queue,
                &v_texture,
                &frame.v,
                frame.width / 2,
                frame.height / 2,
                layer as u32,
            );
        }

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
        let y_view = plane_view(&y_texture);
        let u_view = plane_view(&u_texture);
        let v_view = plane_view(&v_texture);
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
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("yuv-blend"),
            layout: &bind_group_layout,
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
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: uniform.as_entire_binding(),
                },
            ],
        });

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
            surface,
            device,
            queue,
            config,
            pipeline,
            bind_group,
            uniform,
            egui_ctx,
            egui_state,
            egui_renderer,
            info,
            needs_reconfigure: false,
            _planes: [y_texture, u_texture, v_texture],
        })
    }

    pub fn info(&self) -> &RendererInfo {
        &self.info
    }

    pub fn on_window_event(&mut self, window: &Window, event: &WindowEvent) {
        let _ = self.egui_state.on_window_event(window, event);
    }

    pub fn resize(&mut self, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 {
            return;
        }
        self.config.width = size.width;
        self.config.height = size.height;
        self.surface.configure(&self.device, &self.config);
        self.info.surface_size = size;
    }

    /// Render one frame and present it. `acquire` and `present` cover the two
    /// calls the probe cares about; `presented` is false when the surface asked
    /// us to skip (timeout, occluded, lost).
    pub fn render(
        &mut self,
        window: &Window,
        blend: f32,
        overlay: &OverlayStats,
    ) -> RendererResult<FrameTiming> {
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
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(FrameTiming {
                    acquire,
                    present: Duration::ZERO,
                    presented: false,
                });
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                return Ok(FrameTiming {
                    acquire,
                    present: Duration::ZERO,
                    presented: false,
                });
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                return Err(error("surface acquisition failed validation"));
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

fn texture_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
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

//! GPU video path: direct YUV plane upload, WGSL BT.709 and Fifo present.
//!
//! The shader samples three R8 planes uploaded with their decoder row strides.
//! There is no CPU pixel conversion, scaling or readback in this path.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytemuck::cast_slice;
use nova_playback::VideoFrame;
use winit::dpi::PhysicalSize;
use winit::window::Window;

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

/// Aspect-fit video rectangle in NDC, returned as `[min_x, min_y, max_x, max_y]`.
pub fn fit_rect(
    surface_width: u32,
    surface_height: u32,
    video_width: u32,
    video_height: u32,
) -> [f32; 4] {
    if surface_width == 0 || surface_height == 0 || video_width == 0 || video_height == 0 {
        return [-1.0, -1.0, 1.0, 1.0];
    }
    let surface_aspect = f64::from(surface_width) / f64::from(surface_height);
    let video_aspect = f64::from(video_width) / f64::from(video_height);
    if video_aspect >= surface_aspect {
        let scale_y = (surface_aspect / video_aspect) as f32;
        [-1.0, -scale_y, 1.0, scale_y]
    } else {
        let scale_x = (video_aspect / surface_aspect) as f32;
        [-scale_x, -1.0, scale_x, 1.0]
    }
}

pub fn chroma_dimension(value: u32) -> u32 {
    value.div_ceil(2).max(1)
}

/// The YUV pipeline, surface-free so tests can render into an offscreen target.
pub struct VideoPipeline {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniform: wgpu::Buffer,
}

impl VideoPipeline {
    pub fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("yuv-video"),
            source: wgpu::ShaderSource::Wgsl(include_str!("video.wgsl").into()),
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("yuv-video"),
            entries: &[
                plane_entry(0),
                plane_entry(1),
                plane_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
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
            label: Some("yuv-video"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("video-rect"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("yuv-video"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("yuv-video"),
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
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        Self {
            pipeline,
            bind_group_layout,
            sampler,
            uniform,
        }
    }

    pub fn create_textures(
        &self,
        device: &wgpu::Device,
        width: u32,
        height: u32,
    ) -> Result<YuvTextures, GpuError> {
        YuvTextures::new(
            device,
            &self.bind_group_layout,
            &self.sampler,
            &self.uniform,
            width,
            height,
        )
    }

    pub fn set_rect(&self, queue: &wgpu::Queue, rect: [f32; 4]) {
        queue.write_buffer(&self.uniform, 0, cast_slice(&rect));
    }

    /// Clear the target to black and draw the fitted quad.
    pub fn draw(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        bind_group: &wgpu::BindGroup,
    ) {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("video"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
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
        pass.set_bind_group(0, bind_group, &[]);
        pass.draw(0..4, 0..1);
    }
}

fn plane_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

/// Three R8 planes and the bind group that samples them. YUV420p arrives as
/// separate U/V planes, so R8 avoids the CPU U/V interleave an Rg8 chroma
/// texture would require; an NV12 decoder can map its interleaved plane to Rg8
/// later without changing the shader's sampling model.
pub struct YuvTextures {
    width: u32,
    height: u32,
    chroma_width: u32,
    chroma_height: u32,
    y: wgpu::Texture,
    u: wgpu::Texture,
    v: wgpu::Texture,
    pub bind_group: wgpu::BindGroup,
}

impl YuvTextures {
    fn new(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        uniform: &wgpu::Buffer,
        width: u32,
        height: u32,
    ) -> Result<Self, GpuError> {
        if width == 0 || height == 0 {
            return Err(GpuError("video dimensions must be non-zero".into()));
        }
        let chroma_width = chroma_dimension(width);
        let chroma_height = chroma_dimension(height);
        let y = plane_texture(device, "y-plane", width, height);
        let u = plane_texture(device, "u-plane", chroma_width, chroma_height);
        let v = plane_texture(device, "v-plane", chroma_width, chroma_height);
        let y_view = y.create_view(&wgpu::TextureViewDescriptor::default());
        let u_view = u.create_view(&wgpu::TextureViewDescriptor::default());
        let v_view = v.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("yuv-video"),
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
        });
        Ok(Self {
            width,
            height,
            chroma_width,
            chroma_height,
            y,
            u,
            v,
            bind_group,
        })
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Upload the three planes directly. `y_stride` and `uv_stride` are the
    /// decoder's row pitches; only the visible width is copied per row.
    pub fn upload(
        &self,
        queue: &wgpu::Queue,
        y: &[u8],
        y_stride: usize,
        u: &[u8],
        v: &[u8],
        uv_stride: usize,
    ) -> Result<(), GpuError> {
        write_plane(queue, &self.y, y, self.width, self.height, y_stride)?;
        write_plane(
            queue,
            &self.u,
            u,
            self.chroma_width,
            self.chroma_height,
            uv_stride,
        )?;
        write_plane(
            queue,
            &self.v,
            v,
            self.chroma_width,
            self.chroma_height,
            uv_stride,
        )?;
        Ok(())
    }
}

fn plane_texture(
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
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn write_plane(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    data: &[u8],
    width: u32,
    height: u32,
    stride: usize,
) -> Result<(), GpuError> {
    if stride < width as usize {
        return Err(GpuError(format!(
            "plane stride {stride} is smaller than width {width}"
        )));
    }
    let needed = stride
        .checked_mul(height as usize)
        .ok_or_else(|| GpuError("plane size overflows usize".into()))?;
    if data.len() < needed {
        return Err(GpuError(format!(
            "plane needs {needed} bytes, got {}",
            data.len()
        )));
    }
    let bytes_per_row =
        u32::try_from(stride).map_err(|_| GpuError("plane stride does not fit in u32".into()))?;
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &data[..needed],
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(bytes_per_row),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    Ok(())
}

/// Surface-backed presenter. It owns the swapchain, the YUV pipeline and the
/// plane textures; uploading a frame only writes three plane textures.
pub struct SurfaceRenderer {
    instance: wgpu::Instance,
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: VideoPipeline,
    textures: YuvTextures,
    info: RendererInfo,
    video_size: Option<(u32, u32)>,
    needs_reconfigure: bool,
    device_lost: Arc<AtomicBool>,
}

impl SurfaceRenderer {
    pub fn new(window: Arc<Window>) -> Result<Self, GpuError> {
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
        if !capabilities
            .present_modes
            .contains(&wgpu::PresentMode::Fifo)
        {
            return Err(GpuError("surface does not support Fifo".into()));
        }
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 1,
            alpha_mode: capabilities
                .alpha_modes
                .first()
                .copied()
                .unwrap_or(wgpu::CompositeAlphaMode::Auto),
            view_formats: vec![],
        };
        surface.configure(&device, &config);

        let pipeline = VideoPipeline::new(&device, format);
        let textures = pipeline.create_textures(&device, 2, 2)?;
        textures.upload(&queue, &[16, 16, 16, 16], 2, &[128], &[128], 1)?;

        let info = RendererInfo {
            adapter: adapter_info.name,
            backend: format!("{:?}", adapter_info.backend),
            driver: format!("{} {}", adapter_info.driver, adapter_info.driver_info)
                .trim()
                .to_owned(),
            format,
            present_mode: wgpu::PresentMode::Fifo,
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
            textures,
            info,
            video_size: None,
            needs_reconfigure: false,
            device_lost,
        })
    }

    pub fn info(&self) -> &RendererInfo {
        &self.info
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
        self.update_rect();
        self.needs_reconfigure = false;
    }

    pub fn upload_frame(&mut self, frame: &VideoFrame) -> Result<(), GpuError> {
        let width =
            u32::try_from(frame.width).map_err(|_| GpuError("frame width overflows u32".into()))?;
        let height = u32::try_from(frame.height)
            .map_err(|_| GpuError("frame height overflows u32".into()))?;
        self.upload_planes(
            width,
            height,
            frame.stride,
            &frame.y,
            &frame.u,
            &frame.v,
            frame.width / 2,
        )
    }

    #[allow(clippy::too_many_arguments)] // one frame: dims, three planes, two strides
    fn upload_planes(
        &mut self,
        width: u32,
        height: u32,
        y_stride: usize,
        y: &[u8],
        u: &[u8],
        v: &[u8],
        uv_stride: usize,
    ) -> Result<(), GpuError> {
        let limit = self.device.limits().max_texture_dimension_2d;
        if width == 0 || height == 0 || width > limit || height > limit {
            return Err(GpuError(format!(
                "video size {width}x{height} is outside 1..={limit}"
            )));
        }
        if self.textures.dimensions() != (width, height) {
            self.textures = self.pipeline.create_textures(&self.device, width, height)?;
            self.video_size = Some((width, height));
            self.update_rect();
        }
        self.textures
            .upload(&self.queue, y, y_stride, u, v, uv_stride)
    }

    fn update_rect(&self) {
        let (video_width, video_height) = self.video_size.unwrap_or((0, 0));
        self.pipeline.set_rect(
            &self.queue,
            fit_rect(
                self.config.width,
                self.config.height,
                video_width,
                video_height,
            ),
        );
    }

    pub fn render(&mut self) -> Result<FrameTiming, GpuError> {
        if self.is_device_lost() {
            return Err(GpuError("device lost".into()));
        }
        if self.needs_reconfigure {
            self.surface.configure(&self.device, &self.config);
            self.needs_reconfigure = false;
        }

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
        self.pipeline
            .draw(&mut encoder, &view, &self.textures.bind_group);
        drop(view);

        let present_start = Instant::now();
        self.queue.submit(Some(encoder.finish()));
        self.queue.present(surface_texture);
        let present = present_start.elapsed();
        Ok(FrameTiming {
            acquire,
            present,
            presented: true,
        })
    }
}

/// Pad a row for a readback copy. Test-only helper; the player never reads back.
#[cfg(test)]
fn padded_row_bytes(width: u32) -> u32 {
    (width * 4).div_ceil(256) * 256
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_rect_keeps_aspect_and_letterboxes() {
        assert_eq!(fit_rect(1920, 1080, 1920, 1080), [-1.0, -1.0, 1.0, 1.0]);
        let square = fit_rect(1000, 1000, 1920, 1080);
        assert_eq!(square[0], -1.0);
        assert_eq!(square[2], 1.0);
        assert!((square[1] + 0.5625).abs() < 1e-5, "{square:?}");
        assert!((square[3] - 0.5625).abs() < 1e-5, "{square:?}");

        let tall = fit_rect(1920, 1080, 1080, 1920);
        assert_eq!(tall[1], -1.0);
        assert_eq!(tall[3], 1.0);
        assert!((tall[2] - 0.316_406_25).abs() < 1e-5, "{tall:?}");
    }

    #[test]
    fn fit_rect_handles_zero_and_resize() {
        assert_eq!(fit_rect(0, 1080, 1920, 1080), [-1.0, -1.0, 1.0, 1.0]);
        assert_eq!(fit_rect(1920, 1080, 0, 1080), [-1.0, -1.0, 1.0, 1.0]);
        let first = fit_rect(1920, 1080, 1280, 720);
        let resized = fit_rect(2560, 1440, 1280, 720);
        assert_eq!(first, resized, "same aspect survives a resize");
    }

    #[test]
    fn chroma_dimensions_cover_odd_frames() {
        assert_eq!(chroma_dimension(1920), 960);
        assert_eq!(chroma_dimension(5), 3);
        assert_eq!(chroma_dimension(1), 1);
        assert_eq!(padded_row_bytes(1920), 7680);
        assert_eq!(padded_row_bytes(1), 256);
    }

    #[test]
    fn write_plane_rejects_bad_stride_and_short_data() {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let Ok(adapter) =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                ..Default::default()
            }))
        else {
            eprintln!("SKIP: no GPU adapter for plane validation test");
            return;
        };
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .expect("device");
        let texture = plane_texture(&device, "test", 4, 4);
        assert!(write_plane(&queue, &texture, &[0; 16], 4, 4, 3).is_err());
        assert!(write_plane(&queue, &texture, &[0; 15], 4, 4, 4).is_err());
        assert!(write_plane(&queue, &texture, &[0; 24], 4, 4, 6).is_ok());
    }
}

//! High-quality WGSL video surface (`video_hq.wgsl`) with selectable scalers,
//! full colorimetry, Video EQ, lightweight debanding, and dithering.

use bytemuck::{Pod, Zeroable};

use crate::gpu::{plane_dimensions, validate_dimensions, PlaneDimensions, RenderError};
use crate::offscreen::{readback_buffer, MAX_PIXELS};
use crate::quality::QualityConfig;
use crate::video_surface::{PoolStats, Yuv420pPlanes};

const COPY_ALIGNMENT: u32 = 256;

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct HqParamsUniform {
    scaler: u32,
    color_matrix: u32,
    color_range: u32,
    dither_mode: u32,

    eq_enabled: u32,
    deband_enabled: u32,
    frame_index: u32,
    _pad0: u32,

    brightness: f32,
    contrast: f32,
    saturation: f32,
    gamma: f32,

    deband_threshold: f32,
    deband_radius: f32,
    _pad1: f32,
    _pad2: f32,
}

impl HqParamsUniform {
    fn from_quality(quality: QualityConfig, frame_index: u32) -> Self {
        let eq = quality.video_eq.clamped();
        let deband = quality.deband.clamped();
        Self {
            scaler: quality.scaler.shader_id(),
            color_matrix: quality.color_matrix.shader_id(),
            color_range: quality.color_range.shader_id(),
            dither_mode: quality.dither.shader_id(),
            eq_enabled: u32::from(!eq.is_neutral()),
            deband_enabled: u32::from(deband.enabled),
            frame_index,
            _pad0: 0,
            brightness: eq.brightness,
            contrast: eq.contrast,
            saturation: eq.saturation,
            gamma: eq.gamma,
            deband_threshold: deband.threshold,
            deband_radius: deband.radius,
            _pad1: 0.0,
            _pad2: 0.0,
        }
    }
}

struct PlaneTextures {
    y: wgpu::Texture,
    uv: wgpu::Texture,
}

struct OffscreenTarget {
    width: u32,
    height: u32,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    readback: wgpu::Buffer,
    row_bytes: u32,
    padded_bytes: u32,
}

/// Persistent high-quality YUV420p -> RGB surface using `video_hq.wgsl`.
///
/// Mirrors [`crate::GpuVideoSurface`]'s zero-per-frame-allocation steady state
/// while adding selectable high-quality scalers (Bilinear, Bicubic Catmull-Rom,
/// Lanczos3, Spline36), BT.601/BT.709/BT.2020 + Limited/Full colorimetry,
/// exact neutral-bypass Video EQ, optional debanding, and 8-bit dithering.
pub struct HqVideoSurface {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniform: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    planes: PlaneTextures,
    dims: PlaneDimensions,
    uv: Vec<u8>,
    quality: QualityConfig,
    frame_index: u32,
    has_upload: bool,
    stats: PoolStats,
    target_format: wgpu::TextureFormat,
    offscreen: Option<OffscreenTarget>,
}

impl HqVideoSurface {
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        width: u32,
        height: u32,
        target_format: wgpu::TextureFormat,
        quality: QualityConfig,
    ) -> Result<Self, RenderError> {
        validate_target_format(target_format)?;
        validate_size(device, width, height)?;

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("hq-video-surface"),
            entries: &[
                texture_entry(0),
                texture_entry(1),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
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
            label: Some("hq-video-surface-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("hq-video-surface-params"),
            size: std::mem::size_of::<HqParamsUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let initial = HqParamsUniform::from_quality(quality, 0);
        queue.write_buffer(&uniform, 0, bytemuck::bytes_of(&initial));

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("hq-video-surface-shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("video_hq.wgsl").into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("hq-video-surface"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("hq-video-surface"),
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

        let dims = plane_dimensions(width, height);
        let (planes, bind_group, uv) =
            build_planes(device, &bind_group_layout, &sampler, &uniform, dims);
        let stats = PoolStats {
            plane_rebuilds: 1,
            frames_uploaded: 0,
            plane_texture_bytes: plane_bytes(dims),
            uv_buffer_bytes: uv.len() as u64,
        };

        Ok(Self {
            device: device.clone(),
            queue: queue.clone(),
            pipeline,
            bind_group_layout,
            sampler,
            uniform,
            bind_group,
            planes,
            dims,
            uv,
            quality,
            frame_index: 0,
            has_upload: false,
            stats,
            target_format,
            offscreen: None,
        })
    }

    pub fn width(&self) -> u32 {
        self.dims.y_width
    }

    pub fn height(&self) -> u32 {
        self.dims.y_height
    }

    pub fn quality(&self) -> QualityConfig {
        self.quality
    }

    pub fn set_quality(&mut self, quality: QualityConfig) {
        self.quality = quality;
        self.write_uniform();
    }

    pub fn stats(&self) -> PoolStats {
        self.stats
    }

    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    pub fn target_format(&self) -> wgpu::TextureFormat {
        self.target_format
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), RenderError> {
        validate_size(&self.device, width, height)?;
        if width == self.dims.y_width && height == self.dims.y_height {
            return Ok(());
        }
        let dims = plane_dimensions(width, height);
        let (planes, bind_group, uv) = build_planes(
            &self.device,
            &self.bind_group_layout,
            &self.sampler,
            &self.uniform,
            dims,
        );
        self.planes = planes;
        self.bind_group = bind_group;
        self.uv = uv;
        self.dims = dims;
        self.has_upload = false;
        self.stats.plane_rebuilds += 1;
        self.stats.plane_texture_bytes = plane_bytes(dims);
        self.stats.uv_buffer_bytes = self.uv.len() as u64;
        Ok(())
    }

    pub fn upload(&mut self, frame: Yuv420pPlanes<'_>) -> Result<(), RenderError> {
        let dims = self.dims;
        validate_plane(frame.y, dims.y_width, dims.y_height, frame.y_stride, "luma")?;
        validate_plane(frame.u, dims.uv_width, dims.uv_height, frame.u_stride, "U")?;
        validate_plane(frame.v, dims.uv_width, dims.uv_height, frame.v_stride, "V")?;

        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.planes.y,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            frame.y,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(frame.y_stride as u32),
                rows_per_image: Some(dims.y_height),
            },
            wgpu::Extent3d {
                width: dims.y_width,
                height: dims.y_height,
                depth_or_array_layers: 1,
            },
        );

        let uv_width = dims.uv_width as usize;
        let uv_height = dims.uv_height as usize;
        for row in 0..uv_height {
            let u_src = row * frame.u_stride;
            let v_src = row * frame.v_stride;
            let dst = row * uv_width * 2;
            let u_row = &frame.u[u_src..u_src + uv_width];
            let v_row = &frame.v[v_src..v_src + uv_width];
            for (out, (&u, &v)) in self.uv[dst..dst + uv_width * 2]
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(u_row.iter().zip(v_row))
            {
                *out = [u, v];
            }
        }
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.planes.uv,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &self.uv,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(dims.uv_width * 2),
                rows_per_image: Some(dims.uv_height),
            },
            wgpu::Extent3d {
                width: dims.uv_width,
                height: dims.uv_height,
                depth_or_array_layers: 1,
            },
        );

        self.has_upload = true;
        self.stats.frames_uploaded += 1;
        self.frame_index = self.frame_index.wrapping_add(1);
        self.write_uniform();
        Ok(())
    }

    pub fn render(&self, encoder: &mut wgpu::CommandEncoder, target: &wgpu::TextureView) {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("hq-video-surface"),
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
        if self.has_upload {
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
    }

    /// Render the currently uploaded frame to a tightly packed RGBA8 buffer
    /// at `(target_width, target_height)`. Used for offscreen testing and screenshots.
    pub fn render_rgba(
        &mut self,
        target_width: u32,
        target_height: u32,
    ) -> Result<Vec<u8>, RenderError> {
        validate_size(&self.device, target_width, target_height)?;
        self.ensure_offscreen(target_width, target_height);
        let target = self
            .offscreen
            .as_ref()
            .ok_or_else(|| RenderError::Other("offscreen target missing".into()))?;

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("hq-video-surface-offscreen"),
            });
        self.render(&mut encoder, &target.view);
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &target.readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(target.padded_bytes),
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
            &target.readback,
            target_height as usize,
            target.row_bytes as usize,
            target.padded_bytes as usize,
        )?;
        if self.target_format == wgpu::TextureFormat::Bgra8Unorm {
            for pixel in rgba.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        Ok(rgba)
    }

    fn write_uniform(&self) {
        let params = HqParamsUniform::from_quality(self.quality, self.frame_index);
        self.queue
            .write_buffer(&self.uniform, 0, bytemuck::bytes_of(&params));
    }

    fn ensure_offscreen(&mut self, width: u32, height: u32) {
        if self
            .offscreen
            .as_ref()
            .is_some_and(|t| t.width == width && t.height == height)
        {
            return;
        }
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("hq-video-surface-offscreen-target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.target_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let row_bytes = width * 4;
        let padded_bytes = row_bytes.div_ceil(COPY_ALIGNMENT) * COPY_ALIGNMENT;
        let readback = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("hq-video-surface-offscreen-readback"),
            size: u64::from(padded_bytes) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        self.offscreen = Some(OffscreenTarget {
            width,
            height,
            texture,
            view,
            readback,
            row_bytes,
            padded_bytes,
        });
    }
}

fn validate_target_format(target_format: wgpu::TextureFormat) -> Result<(), RenderError> {
    match target_format {
        wgpu::TextureFormat::Rgba8UnormSrgb | wgpu::TextureFormat::Bgra8UnormSrgb => {
            Err(RenderError::UnsupportedTargetFormat(target_format))
        }
        _ => Ok(()),
    }
}

fn validate_size(device: &wgpu::Device, width: u32, height: u32) -> Result<(), RenderError> {
    validate_dimensions(width, height)?;
    let limit = device.limits().max_texture_dimension_2d;
    if width > limit
        || height > limit
        || u64::from(width) * u64::from(height) > u64::from(MAX_PIXELS)
    {
        return Err(RenderError::InvalidPlane(
            "dimensions exceed the texture limit or allocation cap".into(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_plane(
    data: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    name: &str,
) -> Result<(), RenderError> {
    if stride < width as usize {
        return Err(RenderError::InvalidPlane(format!(
            "{name} stride {stride} is smaller than width {width}"
        )));
    }
    if stride > u32::MAX as usize {
        return Err(RenderError::InvalidPlane(format!(
            "{name} stride {stride} exceeds u32"
        )));
    }
    let needed = (height as usize)
        .checked_sub(1)
        .and_then(|rows| rows.checked_mul(stride))
        .and_then(|prefix| prefix.checked_add(width as usize))
        .ok_or_else(|| RenderError::InvalidPlane(format!("{name} plane size overflows usize")))?;
    if data.len() < needed {
        return Err(RenderError::InvalidPlane(format!(
            "{name} plane needs {needed} bytes, got {}",
            data.len()
        )));
    }
    Ok(())
}

fn plane_bytes(dims: PlaneDimensions) -> u64 {
    let luma = u64::from(dims.y_width) * u64::from(dims.y_height);
    let chroma = u64::from(dims.uv_width) * u64::from(dims.uv_height) * 2;
    luma + chroma
}

fn build_planes(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    uniform: &wgpu::Buffer,
    dims: PlaneDimensions,
) -> (PlaneTextures, wgpu::BindGroup, Vec<u8>) {
    let y = plane_texture(
        device,
        "hq-video-surface-y",
        dims.y_width,
        dims.y_height,
        wgpu::TextureFormat::R8Unorm,
    );
    let uv = plane_texture(
        device,
        "hq-video-surface-uv",
        dims.uv_width,
        dims.uv_height,
        wgpu::TextureFormat::Rg8Unorm,
    );
    let y_view = y.create_view(&wgpu::TextureViewDescriptor::default());
    let uv_view = uv.create_view(&wgpu::TextureViewDescriptor::default());
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("hq-video-surface"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&y_view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&uv_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: uniform.as_entire_binding(),
            },
        ],
    });
    let uv_buffer_len = dims.uv_width as usize * dims.uv_height as usize * 2;
    (
        PlaneTextures { y, uv },
        bind_group,
        vec![0u8; uv_buffer_len],
    )
}

fn texture_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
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

fn plane_texture(
    device: &wgpu::Device,
    label: &'static str,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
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
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

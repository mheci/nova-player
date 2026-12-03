//! Surface-free YUV420p -> RGBA8 readback through the existing WGSL shader.
//!
//! No window, surface, winit event loop or display setting is touched: the
//! device is created from a plain adapter, the shader renders into an offscreen
//! texture and the result is copied into a mapped buffer.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::gpu::{plane_dimensions, texture_entry, validate_dimensions, RenderError};

/// Copy rows must be 256-byte aligned; readback is repacked to tight RGBA.
const COPY_ALIGNMENT: u32 = 256;
/// Cap input at 16 M luma samples (64 MiB of RGBA) so bad callers cannot
/// drive an unbounded texture allocation.
pub(crate) const MAX_PIXELS: u32 = 16 * 1024 * 1024;

/// Color interpretation accepted by the offscreen path. The shared shader
/// implements limited-range BT.709 only; other spaces are not silently
/// approximated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorSpace {
    #[default]
    Bt709Limited,
}

/// How `render` should handle the readback buffer.
enum Readback<'a> {
    /// Leave the result on the GPU (e2e probe path).
    None,
    /// Allocate a new RGBA vector (the public `render_yuv` path).
    New,
    /// Repack into a caller-owned buffer (the app engine's pooled path).
    Into(&'a mut Vec<u8>),
}

/// A wgpu device/queue pair with the YUV pipeline, usable without a surface.
pub struct OffscreenRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniform: wgpu::Buffer,
    frame: RefCell<Option<CachedFrame>>,
}

/// One reusable set of planes, bind group, target and readback buffer for a
/// given frame size. The probe renders many frames at one resolution, so this
/// removes per-frame GPU allocation.
struct CachedFrame {
    width: u32,
    height: u32,
    planes: [wgpu::Texture; 3],
    bind_group: wgpu::BindGroup,
    target: wgpu::Texture,
    target_view: wgpu::TextureView,
    readback: wgpu::Buffer,
    row_bytes: u32,
    padded_bytes: u32,
    packed: [Vec<u8>; 3],
}

impl OffscreenRenderer {
    /// Create a headless device from the default adapter.
    pub fn new() -> Result<Self, RenderError> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        }))
        .map_err(|_| RenderError::NoAdapter)?;
        Self::new_with_adapter(adapter)
    }

    /// Create a headless device from an adapter the caller already selected.
    pub fn new_with_adapter(adapter: wgpu::Adapter) -> Result<Self, RenderError> {
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("nova-offscreen"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                ..Default::default()
            }))?;

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("yuv-offscreen"),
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
            label: Some("yuv-offscreen-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("yuv-offscreen-blend"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        // Only layer 0 is used: both planes are uploaded to both layers, so
        // the blend factor in the shared shader is irrelevant.
        queue.write_buffer(&uniform, 0, bytemuck::bytes_of(&[0.0f32; 4]));

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("yuv-offscreen-shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("video.wgsl").into()),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("yuv-offscreen-layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("yuv-offscreen-pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main_offscreen"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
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

        Ok(Self {
            device,
            queue,
            pipeline,
            bind_group_layout,
            sampler,
            uniform,
            frame: RefCell::new(None),
        })
    }

    /// Convert one YUV420p frame into tightly packed RGBA8 (4 bytes per pixel,
    /// no row padding) and synchronously read it back.
    #[allow(clippy::too_many_arguments)] // fixed bridge signature: dims, three planes, two strides, color
    pub fn render_yuv(
        &self,
        width: u32,
        height: u32,
        y: &[u8],
        u: &[u8],
        v: &[u8],
        y_stride: usize,
        uv_stride: usize,
        color: ColorSpace,
    ) -> Result<Vec<u8>, RenderError> {
        self.render(
            width,
            height,
            y,
            u,
            v,
            y_stride,
            uv_stride,
            color,
            Readback::New,
        )?
        .ok_or_else(|| RenderError::Other("offscreen readback missing".into()))
    }

    /// Like [`Self::render_yuv`], but reads back into a caller-owned buffer so a
    /// steady-state pipeline can reuse its output allocation.
    #[allow(clippy::too_many_arguments)] // fixed bridge signature: dims, three planes, two strides, color, out
    pub fn render_yuv_into(
        &self,
        width: u32,
        height: u32,
        y: &[u8],
        u: &[u8],
        v: &[u8],
        y_stride: usize,
        uv_stride: usize,
        color: ColorSpace,
        out: &mut Vec<u8>,
    ) -> Result<(), RenderError> {
        self.render(
            width,
            height,
            y,
            u,
            v,
            y_stride,
            uv_stride,
            color,
            Readback::Into(out),
        )
        .map(|_| ())
    }

    /// Render one YUV420p frame into the cached offscreen target without a
    /// synchronous readback. Use [`Self::render_yuv`] on the pixel-check
    /// subset.
    #[allow(clippy::too_many_arguments)] // same fixed bridge signature
    pub fn render_yuv_no_readback(
        &self,
        width: u32,
        height: u32,
        y: &[u8],
        u: &[u8],
        v: &[u8],
        y_stride: usize,
        uv_stride: usize,
        color: ColorSpace,
    ) -> Result<(), RenderError> {
        self.render(
            width,
            height,
            y,
            u,
            v,
            y_stride,
            uv_stride,
            color,
            Readback::None,
        )
        .map(|_| ())
    }

    #[allow(clippy::too_many_arguments)]
    fn render(
        &self,
        width: u32,
        height: u32,
        y: &[u8],
        u: &[u8],
        v: &[u8],
        y_stride: usize,
        uv_stride: usize,
        _color: ColorSpace,
        readback: Readback<'_>,
    ) -> Result<Option<Vec<u8>>, RenderError> {
        validate_dimensions(width, height)?;
        let limit = self.device.limits().max_texture_dimension_2d;
        if width > limit
            || height > limit
            || u64::from(width) * u64::from(height) > u64::from(MAX_PIXELS)
        {
            return Err(RenderError::InvalidPlane(
                "dimensions exceed texture limit or allocation cap".into(),
            ));
        }
        let dims = plane_dimensions(width, height);
        self.ensure_frame(width, height);
        let mut cache = self.frame.borrow_mut();
        let frame = cache
            .as_mut()
            .ok_or_else(|| RenderError::Other("offscreen cache missing".into()))?;
        let y_changed = packed_plane(
            y,
            width as usize,
            height as usize,
            y_stride,
            &mut frame.packed[0],
        )?;
        let u_changed = packed_plane(
            u,
            dims.uv_width as usize,
            dims.uv_height as usize,
            uv_stride,
            &mut frame.packed[1],
        )?;
        let v_changed = packed_plane(
            v,
            dims.uv_width as usize,
            dims.uv_height as usize,
            uv_stride,
            &mut frame.packed[2],
        )?;
        if y_changed {
            upload_plane(
                &self.queue,
                &frame.planes[0],
                &frame.packed[0],
                width,
                height,
            );
        }
        if u_changed {
            upload_plane(
                &self.queue,
                &frame.planes[1],
                &frame.packed[1],
                dims.uv_width,
                dims.uv_height,
            );
        }
        if v_changed {
            upload_plane(
                &self.queue,
                &frame.planes[2],
                &frame.packed[2],
                dims.uv_width,
                dims.uv_height,
            );
        }

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("yuv-offscreen-frame"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("yuv-offscreen-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &frame.target_view,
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
            pass.set_bind_group(0, &frame.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }

        if !matches!(&readback, Readback::None) {
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &frame.target,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &frame.readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(frame.padded_bytes),
                        rows_per_image: Some(height),
                    },
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
        }
        self.queue.submit(Some(encoder.finish()));

        match readback {
            Readback::None => Ok(None),
            Readback::New => readback_buffer(
                &self.device,
                &frame.readback,
                height as usize,
                frame.row_bytes as usize,
                frame.padded_bytes as usize,
            )
            .map(Some),
            Readback::Into(out) => readback_into(
                &self.device,
                &frame.readback,
                height as usize,
                frame.row_bytes as usize,
                frame.padded_bytes as usize,
                out,
            )
            .map(|_| None),
        }
    }

    /// Rebuild the cached planes/target only when the frame size changes.
    fn ensure_frame(&self, width: u32, height: u32) {
        let mut cache = self.frame.borrow_mut();
        if cache
            .as_ref()
            .is_some_and(|frame| frame.width == width && frame.height == height)
        {
            return;
        }
        *cache = Some(build_frame(
            &self.device,
            &self.bind_group_layout,
            &self.sampler,
            &self.uniform,
            width,
            height,
        ));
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

fn build_frame(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    uniform: &wgpu::Buffer,
    width: u32,
    height: u32,
) -> CachedFrame {
    let dims = plane_dimensions(width, height);
    let planes = [
        plane_texture(device, "yuv-offscreen-y", width, height),
        plane_texture(device, "yuv-offscreen-u", dims.uv_width, dims.uv_height),
        plane_texture(device, "yuv-offscreen-v", dims.uv_width, dims.uv_height),
    ];
    let views: Vec<_> = planes
        .iter()
        .map(|texture| {
            texture.create_view(&wgpu::TextureViewDescriptor {
                dimension: Some(wgpu::TextureViewDimension::D2Array),
                ..Default::default()
            })
        })
        .collect();
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("yuv-offscreen-bind-group"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&views[0]),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&views[1]),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(&views[2]),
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
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("yuv-offscreen-target"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
    let row_bytes = width * 4;
    let padded_bytes = row_bytes.div_ceil(COPY_ALIGNMENT) * COPY_ALIGNMENT;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("yuv-offscreen-readback"),
        size: u64::from(padded_bytes) * u64::from(height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    CachedFrame {
        width,
        height,
        planes,
        bind_group,
        target,
        target_view,
        readback,
        row_bytes,
        padded_bytes,
        packed: [Vec::new(), Vec::new(), Vec::new()],
    }
}

fn upload_plane(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    data: &[u8],
    width: u32,
    height: u32,
) {
    for layer in 0..2 {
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
}

pub(crate) fn readback_buffer(
    device: &wgpu::Device,
    buffer: &wgpu::Buffer,
    height: usize,
    row_bytes: usize,
    padded_bytes: usize,
) -> Result<Vec<u8>, RenderError> {
    let mut rgba = Vec::new();
    readback_into(device, buffer, height, row_bytes, padded_bytes, &mut rgba)?;
    Ok(rgba)
}

fn readback_into(
    device: &wgpu::Device,
    buffer: &wgpu::Buffer,
    height: usize,
    row_bytes: usize,
    padded_bytes: usize,
    out: &mut Vec<u8>,
) -> Result<(), RenderError> {
    let ready = Arc::new(AtomicBool::new(false));
    let flag = ready.clone();
    buffer.map_async(wgpu::MapMode::Read, .., move |result| {
        if result.is_ok() {
            flag.store(true, Ordering::SeqCst);
        }
    });
    for _ in 0..4 {
        // Bounded wait: a wedged device must not hang the readback call.
        let _ = device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(std::time::Duration::from_secs(30)),
        });
        if ready.load(Ordering::SeqCst) {
            break;
        }
        std::thread::yield_now();
    }
    if !ready.load(Ordering::SeqCst) {
        return Err(RenderError::Other(
            "offscreen readback did not complete".into(),
        ));
    }
    let view = buffer
        .get_mapped_range(..)
        .map_err(|error| RenderError::Other(error.to_string()))?;
    let needed = row_bytes
        .checked_mul(height)
        .ok_or_else(|| RenderError::Other("readback size overflows usize".into()))?;
    out.clear();
    out.try_reserve_exact(needed)
        .map_err(|error| RenderError::Other(error.to_string()))?;
    for row in 0..height {
        let start = row * padded_bytes;
        let bytes = view.get(start..start + row_bytes).ok_or_else(|| {
            RenderError::Other("offscreen readback is shorter than expected".into())
        })?;
        out.extend_from_slice(bytes);
    }
    drop(view);
    buffer.unmap();
    Ok(())
}

/// Copy each row out of a possibly padded plane into a reusable tight buffer.
fn packed_plane(
    data: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    packed: &mut Vec<u8>,
) -> Result<bool, RenderError> {
    if stride < width {
        return Err(RenderError::InvalidPlane(
            "stride is smaller than the plane width".into(),
        ));
    }
    let needed = stride
        .checked_mul(height)
        .ok_or_else(|| RenderError::InvalidPlane("plane size overflows usize".into()))?;
    if data.len() < needed {
        return Err(RenderError::InvalidPlane(format!(
            "plane needs {needed} bytes, got {}",
            data.len()
        )));
    }
    let total = width
        .checked_mul(height)
        .ok_or_else(|| RenderError::InvalidPlane("plane size overflows usize".into()))?;
    let unchanged = packed.len() == total
        && (0..height).all(|row| {
            let start = row * stride;
            data.get(start..start + width)
                .is_some_and(|bytes| bytes == &packed[row * width..(row + 1) * width])
        });
    if unchanged {
        return Ok(false);
    }
    packed.clear();
    packed.reserve(total);
    for row in 0..height {
        let start = row * stride;
        let bytes = data
            .get(start..start + width)
            .ok_or_else(|| RenderError::InvalidPlane("row exceeds plane length".into()))?;
        packed.extend_from_slice(bytes);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synthetic::rgb_to_yuv709;

    fn renderer_or_skip() -> Option<OffscreenRenderer> {
        match OffscreenRenderer::new() {
            Ok(renderer) => Some(renderer),
            Err(RenderError::NoAdapter) => {
                eprintln!("SKIP: no GPU adapter available for offscreen render tests");
                None
            }
            Err(error) => panic!("offscreen device creation failed: {error}"),
        }
    }

    fn solid_planes(rgb: [u8; 3], width: u32, height: u32) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let yuv = rgb_to_yuv709(rgb);
        let cw = width.div_ceil(2) as usize;
        let ch = height.div_ceil(2) as usize;
        (
            vec![yuv[0]; (width * height) as usize],
            vec![yuv[1]; cw * ch],
            vec![yuv[2]; cw * ch],
        )
    }

    fn assert_pixel(rgba: &[u8], pixel: usize, expected: [u8; 3]) {
        let base = pixel * 4;
        for (channel, want) in expected.iter().enumerate() {
            let got = rgba[base + channel];
            assert!(
                got.abs_diff(*want) <= 4,
                "pixel {pixel} channel {channel}: expected {want}, got {got}"
            );
        }
        assert_eq!(rgba[base + 3], 255, "alpha must be opaque");
    }

    #[test]
    fn known_bt709_colors_offscreen() {
        let Some(renderer) = renderer_or_skip() else {
            return;
        };
        for rgb in [
            [0, 0, 0],
            [255, 255, 255],
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
        ] {
            let (y, u, v) = solid_planes(rgb, 2, 2);
            let out = renderer
                .render_yuv(2, 2, &y, &u, &v, 2, 1, ColorSpace::Bt709Limited)
                .unwrap();
            assert_eq!(out.len(), 16, "tight RGBA for 2x2");
            assert_pixel(&out, 0, rgb);
            assert_pixel(&out, 3, rgb);
        }
    }

    #[test]
    fn row_gradient_is_top_down() {
        let Some(renderer) = renderer_or_skip() else {
            return;
        };
        let (width, height) = (5u32, 4u32);
        let greys = [0u8, 80, 160, 240];
        let mut y = vec![0u8; (width * height) as usize];
        let chroma = width.div_ceil(2) as usize * height.div_ceil(2) as usize;
        for (row, grey) in greys.iter().enumerate() {
            let luma = rgb_to_yuv709([*grey, *grey, *grey])[0];
            y[row * width as usize..(row + 1) * width as usize].fill(luma);
        }
        let out = renderer
            .render_yuv(
                width,
                height,
                &y,
                &vec![128; chroma],
                &vec![128; chroma],
                width as usize,
                width.div_ceil(2) as usize,
                ColorSpace::Bt709Limited,
            )
            .unwrap();
        assert_eq!(out.len(), (width * height * 4) as usize);
        for (row, grey) in greys.iter().enumerate() {
            for col in 0..width as usize {
                assert_pixel(&out, row * width as usize + col, [*grey, *grey, *grey]);
            }
        }
    }

    #[test]
    fn odd_dimensions_and_stride_padding() {
        let Some(renderer) = renderer_or_skip() else {
            return;
        };
        let (y, u, v) = solid_planes([0, 0, 255], 5, 3);
        let out = renderer
            .render_yuv(5, 3, &y, &u, &v, 5, 3, ColorSpace::Bt709Limited)
            .unwrap();
        assert_eq!(out.len(), 5 * 3 * 4);
        assert_pixel(&out, 14, [0, 0, 255]);

        let mut y_padded = vec![16u8; 4 * 8];
        let mut u_padded = vec![128u8; 2 * 6];
        let mut v_padded = vec![128u8; 2 * 6];
        for row in 0..4 {
            y_padded[row * 8..row * 8 + 4].fill(235);
        }
        u_padded.fill(128);
        v_padded.fill(128);
        let out = renderer
            .render_yuv(
                4,
                4,
                &y_padded,
                &u_padded,
                &v_padded,
                8,
                6,
                ColorSpace::Bt709Limited,
            )
            .unwrap();
        assert_eq!(out.len(), 4 * 4 * 4);
        for pixel in 0..16 {
            assert_pixel(&out, pixel, [255, 255, 255]);
        }
    }

    #[test]
    fn invalid_planes_return_errors() {
        let Some(renderer) = renderer_or_skip() else {
            return;
        };
        let (y, u, v) = solid_planes([255, 255, 255], 2, 2);
        assert!(renderer
            .render_yuv(0, 2, &y, &u, &v, 2, 1, ColorSpace::Bt709Limited)
            .is_err());
        assert!(renderer
            .render_yuv(2, 2, &y, &u, &v, 1, 1, ColorSpace::Bt709Limited)
            .is_err());
        assert!(renderer
            .render_yuv(2, 2, &y[..3], &u, &v, 2, 1, ColorSpace::Bt709Limited)
            .is_err());
        assert!(renderer
            .render_yuv(2, 2, &y, &u[..0], &v, 2, 1, ColorSpace::Bt709Limited)
            .is_err());
        assert!(renderer
            .render_yuv(
                u32::MAX,
                u32::MAX,
                &y,
                &u,
                &v,
                usize::MAX,
                usize::MAX,
                ColorSpace::Bt709Limited,
            )
            .is_err());
    }

    #[test]
    fn reused_output_buffer_receives_exact_frame() {
        let Some(renderer) = renderer_or_skip() else {
            return;
        };
        let mut out = vec![0u8; 16];
        let (y, u, v) = solid_planes([255, 0, 0], 2, 2);
        renderer
            .render_yuv_into(2, 2, &y, &u, &v, 2, 1, ColorSpace::Bt709Limited, &mut out)
            .unwrap();
        assert_eq!(out.len(), 16);
        assert_pixel(&out, 0, [255, 0, 0]);

        let (y, u, v) = solid_planes([0, 0, 255], 2, 2);
        renderer
            .render_yuv_into(2, 2, &y, &u, &v, 2, 1, ColorSpace::Bt709Limited, &mut out)
            .unwrap();
        assert_eq!(out.len(), 16);
        assert_pixel(&out, 3, [0, 0, 255]);
    }

    #[test]
    fn renders_1080p_with_exact_readback_length() {
        let Some(renderer) = renderer_or_skip() else {
            return;
        };
        let width = 1920u32;
        let height = 1080u32;
        let (y, u, v) = solid_planes([255, 255, 255], width, height);
        let start = std::time::Instant::now();
        let out = renderer
            .render_yuv(
                width,
                height,
                &y,
                &u,
                &v,
                width as usize,
                960,
                ColorSpace::Bt709Limited,
            )
            .unwrap();
        let elapsed = start.elapsed();
        eprintln!("offscreen 1920x1080 submit+readback: {elapsed:?}");
        assert_eq!(out.len(), (width * height * 4) as usize);
        assert_pixel(&out, 0, [255, 255, 255]);
        assert_pixel(&out, (width * height - 1) as usize, [255, 255, 255]);
    }

    #[test]
    fn no_readback_reuses_the_cached_target() {
        let Some(renderer) = renderer_or_skip() else {
            return;
        };
        let (y, u, v) = solid_planes([0, 0, 255], 4, 4);
        for _ in 0..2 {
            renderer
                .render_yuv_no_readback(4, 4, &y, &u, &v, 4, 2, ColorSpace::Bt709Limited)
                .unwrap();
        }
        let out = renderer
            .render_yuv(4, 4, &y, &u, &v, 4, 2, ColorSpace::Bt709Limited)
            .unwrap();
        assert_eq!(out.len(), 4 * 4 * 4);
        assert_pixel(&out, 0, [0, 0, 255]);
        assert_pixel(&out, 15, [0, 0, 255]);
    }
}

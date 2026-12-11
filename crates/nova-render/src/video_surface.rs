//! Persistent, readback-free GPU video surface for windowed playback.
//!
//! One [`GpuVideoSurface`] owns a luma `R8Unorm` texture and an interleaved
//! chroma `Rg8Unorm` texture at the source dimensions. Uploading writes the
//! caller's planes through `Queue::write_texture`; the U/V planes are
//! interleaved into one fixed-size buffer allocated on resize. Rendering draws
//! a fullscreen triangle into a caller-provided view. Nothing is read back, and
//! no texture, bind group or buffer is created per frame.

use crate::gpu::{plane_dimensions, validate_dimensions, PlaneDimensions, RenderError};
use crate::offscreen::MAX_PIXELS;

/// One YUV420p frame with per-plane row strides in bytes. Row 0 is the top row.
///
/// Each stride is the distance between consecutive rows in that plane, so U and
/// V may use different strides. [`GpuVideoSurface::upload`] interleaves U and V
/// into the surface's single `Rg8Unorm` chroma texture.
pub struct Yuv420pPlanes<'a> {
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub y_stride: usize,
    pub u_stride: usize,
    pub v_stride: usize,
}

/// Resource counters for a [`GpuVideoSurface`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolStats {
    /// Times the plane textures and bind group were created. Changes only when
    /// the frame dimensions change.
    pub plane_rebuilds: u64,
    /// Frames accepted by [`GpuVideoSurface::upload`].
    pub frames_uploaded: u64,
    /// Logical bytes of the persistent luma and chroma textures.
    pub plane_texture_bytes: u64,
    /// Fixed size of the persistent chroma interleave buffer.
    pub uv_buffer_bytes: u64,
}

impl PoolStats {
    /// Persistent GPU plus CPU bytes held by the surface.
    pub fn allocated_bytes(&self) -> u64 {
        self.plane_texture_bytes + self.uv_buffer_bytes
    }
}

struct PlaneTextures {
    y: wgpu::Texture,
    uv: wgpu::Texture,
}

/// A reusable YUV420p -> RGB surface for a window swapchain or any render target.
///
/// `target_format` must match the view passed to [`Self::render`] (for example
/// the surface's `Bgra8Unorm` format). The shader writes gamma-encoded BT.709
/// values, so sRGB formats are rejected with
/// [`RenderError::UnsupportedTargetFormat`].
pub struct GpuVideoSurface {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    bind_group: wgpu::BindGroup,
    planes: PlaneTextures,
    dims: PlaneDimensions,
    uv: Vec<u8>,
    has_upload: bool,
    stats: PoolStats,
}

impl GpuVideoSurface {
    /// Build the pipeline and the initial plane textures.
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        width: u32,
        height: u32,
        target_format: wgpu::TextureFormat,
    ) -> Result<Self, RenderError> {
        validate_target_format(target_format)?;
        validate_size(device, width, height)?;

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("gpu-video-surface"),
            entries: &[
                texture_entry(0),
                texture_entry(1),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("gpu-video-surface-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("gpu-video-surface-shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("video_surface.wgsl").into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("gpu-video-surface"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("gpu-video-surface"),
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
        let (planes, bind_group, uv) = build_planes(device, &bind_group_layout, &sampler, dims);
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
            bind_group,
            planes,
            dims,
            uv,
            has_upload: false,
            stats,
        })
    }

    pub fn width(&self) -> u32 {
        self.dims.y_width
    }

    pub fn height(&self) -> u32 {
        self.dims.y_height
    }

    /// Bind group for a caller-built swapchain pipeline with the same layout.
    pub fn bind_group(&self) -> &wgpu::BindGroup {
        &self.bind_group
    }

    /// Layout consumed by [`Self::bind_group`].
    pub fn bind_group_layout(&self) -> &wgpu::BindGroupLayout {
        &self.bind_group_layout
    }

    /// Pipeline that draws [`Self::bind_group`] into the format passed to
    /// [`Self::new`]. Use it directly for custom passes and viewports.
    pub fn pipeline(&self) -> &wgpu::RenderPipeline {
        &self.pipeline
    }

    pub fn stats(&self) -> PoolStats {
        self.stats
    }

    /// Recreate the plane textures and bind group when the frame size changes.
    /// A same-size call is a no-op, so a steady-state player never rebuilds.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), RenderError> {
        validate_size(&self.device, width, height)?;
        if width == self.dims.y_width && height == self.dims.y_height {
            return Ok(());
        }
        let dims = plane_dimensions(width, height);
        let (planes, bind_group, uv) =
            build_planes(&self.device, &self.bind_group_layout, &self.sampler, dims);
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

    /// Upload one frame. All three planes are validated before anything is
    /// written, so a rejected frame leaves the previous textures untouched.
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
        Ok(())
    }

    /// Draw the uploaded frame into `target`, clearing it to black first.
    ///
    /// Before the first upload after construction or a resize, the pass only
    /// clears; uninitialized plane textures are never sampled. Any target size
    /// works: a different size is scaled by the linear sampler on the GPU. For
    /// a sub-rect or a pass that must not clear, use [`Self::pipeline`] and
    /// [`Self::bind_group`] in your own render pass.
    pub fn render(&self, encoder: &mut wgpu::CommandEncoder, target: &wgpu::TextureView) {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("gpu-video-surface"),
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

fn validate_plane(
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
    // The final row may be tight: only rows before it carry the full stride.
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
    dims: PlaneDimensions,
) -> (PlaneTextures, wgpu::BindGroup, Vec<u8>) {
    let y = plane_texture(
        device,
        "gpu-video-surface-y",
        dims.y_width,
        dims.y_height,
        wgpu::TextureFormat::R8Unorm,
    );
    let uv = plane_texture(
        device,
        "gpu-video-surface-uv",
        dims.uv_width,
        dims.uv_height,
        wgpu::TextureFormat::Rg8Unorm,
    );
    let y_view = y.create_view(&wgpu::TextureViewDescriptor::default());
    let uv_view = uv.create_view(&wgpu::TextureViewDescriptor::default());
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("gpu-video-surface"),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::offscreen::{readback_buffer, ColorSpace};
    use crate::schedule::{duration_stats, DurationStats};
    use crate::synthetic::rgb_to_yuv709;
    use crate::test_support::{gpu_test_lock, require_device, require_offscreen};
    use std::time::{Duration, Instant};

    const TARGET_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

    fn solid_planes(
        rgb: [u8; 3],
        width: u32,
        height: u32,
        y_stride: usize,
        uv_stride: usize,
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let yuv = rgb_to_yuv709(rgb);
        let chroma_width = width.div_ceil(2) as usize;
        let chroma_height = height.div_ceil(2) as usize;
        // Padding bytes are extreme values, so a stride bug changes the frame.
        let mut y = vec![0xEE; y_stride * height as usize];
        for row in 0..height as usize {
            y[row * y_stride..row * y_stride + width as usize].fill(yuv[0]);
        }
        let mut u = vec![0xAA; uv_stride * chroma_height];
        let mut v = vec![0x55; uv_stride * chroma_height];
        for row in 0..chroma_height {
            u[row * uv_stride..row * uv_stride + chroma_width].fill(yuv[1]);
            v[row * uv_stride..row * uv_stride + chroma_width].fill(yuv[2]);
        }
        (y, u, v)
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

    fn render_readback(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface: &GpuVideoSurface,
        width: u32,
        height: u32,
    ) -> Vec<u8> {
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("gpu-video-surface-test-target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TARGET_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let row_bytes = width * 4;
        let padded = row_bytes.div_ceil(256) * 256;
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("gpu-video-surface-test-readback"),
            size: u64::from(padded) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("gpu-video-surface-test"),
        });
        surface.render(&mut encoder, &view);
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
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        queue.submit(Some(encoder.finish()));
        readback_buffer(
            device,
            &buffer,
            height as usize,
            row_bytes as usize,
            padded as usize,
        )
        .expect("gpu-video-surface readback")
    }

    #[test]
    fn render_before_first_upload_is_black() {
        let _gpu = gpu_test_lock();
        let (device, queue) = require_device();
        let mut surface = GpuVideoSurface::new(&device, &queue, 4, 4, TARGET_FORMAT).unwrap();
        let rgba = render_readback(&device, &queue, &surface, 4, 4);
        assert_eq!(rgba.len(), 4 * 4 * 4);
        for pixel in 0..16 {
            assert_pixel(&rgba, pixel, [0, 0, 0]);
        }

        // A resize builds fresh, uninitialized planes; they must not be sampled
        // until the next upload either.
        surface.resize(6, 2).unwrap();
        let rgba = render_readback(&device, &queue, &surface, 6, 2);
        assert_eq!(rgba.len(), 6 * 2 * 4);
        for pixel in 0..12 {
            assert_pixel(&rgba, pixel, [0, 0, 0]);
        }
    }

    #[test]
    fn srgb_targets_are_rejected() {
        for format in [
            wgpu::TextureFormat::Rgba8UnormSrgb,
            wgpu::TextureFormat::Bgra8UnormSrgb,
        ] {
            assert_eq!(
                validate_target_format(format),
                Err(RenderError::UnsupportedTargetFormat(format))
            );
        }
        assert!(validate_target_format(wgpu::TextureFormat::Rgba8Unorm).is_ok());
        assert!(validate_target_format(wgpu::TextureFormat::Bgra8Unorm).is_ok());
    }

    #[test]
    fn known_bt709_colors_render_to_caller_target() {
        let _gpu = gpu_test_lock();
        let (device, queue) = require_device();
        let mut surface = GpuVideoSurface::new(&device, &queue, 4, 4, TARGET_FORMAT).unwrap();
        for rgb in [
            [0, 0, 0],
            [255, 255, 255],
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
        ] {
            let (y, u, v) = solid_planes(rgb, 4, 4, 6, 3);
            surface
                .upload(Yuv420pPlanes {
                    y: &y,
                    u: &u,
                    v: &v,
                    y_stride: 6,
                    u_stride: 3,
                    v_stride: 3,
                })
                .unwrap();
            let rgba = render_readback(&device, &queue, &surface, 4, 4);
            assert_eq!(rgba.len(), 4 * 4 * 4);
            for pixel in [0, 5, 15] {
                assert_pixel(&rgba, pixel, rgb);
            }
        }
    }

    #[test]
    fn row_gradient_is_top_down() {
        let _gpu = gpu_test_lock();
        let (device, queue) = require_device();
        let (width, height) = (5u32, 4u32);
        let greys = [0u8, 80, 160, 240];
        let mut y = vec![0u8; (width * height) as usize];
        for (row, grey) in greys.iter().enumerate() {
            let luma = rgb_to_yuv709([*grey; 3])[0];
            y[row * width as usize..(row + 1) * width as usize].fill(luma);
        }
        let chroma = width.div_ceil(2) as usize * height.div_ceil(2) as usize;
        let u = vec![128u8; chroma];
        let v = vec![128u8; chroma];
        let mut surface =
            GpuVideoSurface::new(&device, &queue, width, height, TARGET_FORMAT).unwrap();
        surface
            .upload(Yuv420pPlanes {
                y: &y,
                u: &u,
                v: &v,
                y_stride: width as usize,
                u_stride: width.div_ceil(2) as usize,
                v_stride: width.div_ceil(2) as usize,
            })
            .unwrap();
        let rgba = render_readback(&device, &queue, &surface, width, height);
        for (row, grey) in greys.iter().enumerate() {
            for col in 0..width as usize {
                assert_pixel(&rgba, row * width as usize + col, [*grey; 3]);
            }
        }
    }

    #[test]
    fn odd_dimensions_and_stride_padding() {
        let _gpu = gpu_test_lock();
        let (device, queue) = require_device();
        let (y, u, v) = solid_planes([0, 0, 255], 5, 3, 7, 4);
        let mut surface = GpuVideoSurface::new(&device, &queue, 5, 3, TARGET_FORMAT).unwrap();
        surface
            .upload(Yuv420pPlanes {
                y: &y,
                u: &u,
                v: &v,
                y_stride: 7,
                u_stride: 4,
                v_stride: 4,
            })
            .unwrap();
        let rgba = render_readback(&device, &queue, &surface, 5, 3);
        assert_eq!(rgba.len(), 5 * 3 * 4);
        for pixel in 0..15 {
            assert_pixel(&rgba, pixel, [0, 0, 255]);
        }
    }

    #[test]
    fn different_uv_strides_are_accepted() {
        let _gpu = gpu_test_lock();
        let (device, queue) = require_device();
        let (width, height) = (4u32, 4u32);
        let yuv = rgb_to_yuv709([0, 0, 255]);
        let chroma_width = width.div_ceil(2) as usize;
        let chroma_height = height.div_ceil(2) as usize;
        let y = vec![yuv[0]; (width * height) as usize];
        let mut u = vec![0xAA; 3 * chroma_height];
        let mut v = vec![0x55; 5 * chroma_height];
        for row in 0..chroma_height {
            u[row * 3..row * 3 + chroma_width].fill(yuv[1]);
            v[row * 5..row * 5 + chroma_width].fill(yuv[2]);
        }
        let mut surface =
            GpuVideoSurface::new(&device, &queue, width, height, TARGET_FORMAT).unwrap();
        surface
            .upload(Yuv420pPlanes {
                y: &y,
                u: &u,
                v: &v,
                y_stride: width as usize,
                u_stride: 3,
                v_stride: 5,
            })
            .unwrap();
        let rgba = render_readback(&device, &queue, &surface, width, height);
        for pixel in 0..16 {
            assert_pixel(&rgba, pixel, [0, 0, 255]);
        }
    }

    #[test]
    fn tight_final_row_is_accepted() {
        let _gpu = gpu_test_lock();
        let (device, queue) = require_device();
        let (y, u, v) = solid_planes([255, 255, 255], 4, 3, 8, 4);
        // Drop the padding after the last row in each plane.
        let y = &y[..(2 * 8 + 4)];
        let u = &u[..(4 + 2)];
        let v = &v[..(4 + 2)];
        let mut surface = GpuVideoSurface::new(&device, &queue, 4, 3, TARGET_FORMAT).unwrap();
        assert!(surface
            .upload(Yuv420pPlanes {
                y: &y[..19],
                u,
                v,
                y_stride: 8,
                u_stride: 4,
                v_stride: 4,
            })
            .is_err());
        surface
            .upload(Yuv420pPlanes {
                y,
                u,
                v,
                y_stride: 8,
                u_stride: 4,
                v_stride: 4,
            })
            .unwrap();
        let rgba = render_readback(&device, &queue, &surface, 4, 3);
        assert_eq!(rgba.len(), 4 * 3 * 4);
        for pixel in 0..12 {
            assert_pixel(&rgba, pixel, [255, 255, 255]);
        }
    }

    #[test]
    fn resize_rebuilds_planes_only_on_dimension_change() {
        let _gpu = gpu_test_lock();
        let (device, queue) = require_device();
        let mut surface = GpuVideoSurface::new(&device, &queue, 4, 2, TARGET_FORMAT).unwrap();
        assert_eq!(surface.stats().plane_rebuilds, 1);
        let (y, u, v) = solid_planes([255, 0, 0], 4, 2, 4, 2);
        for _ in 0..4 {
            surface
                .upload(Yuv420pPlanes {
                    y: &y,
                    u: &u,
                    v: &v,
                    y_stride: 4,
                    u_stride: 2,
                    v_stride: 2,
                })
                .unwrap();
        }
        assert_eq!(surface.stats().plane_rebuilds, 1);

        surface.resize(6, 3).unwrap();
        assert_eq!(surface.stats().plane_rebuilds, 2);
        assert_eq!((surface.width(), surface.height()), (6, 3));
        let (y, u, v) = solid_planes([0, 255, 0], 6, 3, 6, 3);
        surface
            .upload(Yuv420pPlanes {
                y: &y,
                u: &u,
                v: &v,
                y_stride: 6,
                u_stride: 3,
                v_stride: 3,
            })
            .unwrap();
        let rgba = render_readback(&device, &queue, &surface, 6, 3);
        for pixel in 0..18 {
            assert_pixel(&rgba, pixel, [0, 255, 0]);
        }

        surface.resize(6, 3).unwrap();
        assert_eq!(surface.stats().plane_rebuilds, 2);
    }

    #[test]
    fn steady_state_pool_does_not_grow() {
        let _gpu = gpu_test_lock();
        let (device, queue) = require_device();
        let (width, height) = (64u32, 48u32);
        let mut surface =
            GpuVideoSurface::new(&device, &queue, width, height, TARGET_FORMAT).unwrap();
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("gpu-video-surface-pool-target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TARGET_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let (y, u, v) = solid_planes([128, 128, 128], width, height, 64, 32);

        surface
            .upload(Yuv420pPlanes {
                y: &y,
                u: &u,
                v: &v,
                y_stride: 64,
                u_stride: 32,
                v_stride: 32,
            })
            .unwrap();
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("gpu-video-surface-pool"),
        });
        surface.render(&mut encoder, &view);
        queue.submit(Some(encoder.finish()));
        let first = surface.stats();

        const FRAMES: u64 = 120;
        for _ in 1..FRAMES {
            surface
                .upload(Yuv420pPlanes {
                    y: &y,
                    u: &u,
                    v: &v,
                    y_stride: 64,
                    u_stride: 32,
                    v_stride: 32,
                })
                .unwrap();
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("gpu-video-surface-pool"),
            });
            surface.render(&mut encoder, &view);
            queue.submit(Some(encoder.finish()));
        }
        let last = surface.stats();
        assert_eq!(last.plane_rebuilds, first.plane_rebuilds);
        assert_eq!(last.uv_buffer_bytes, first.uv_buffer_bytes);
        assert_eq!(last.plane_texture_bytes, first.plane_texture_bytes);
        assert_eq!(last.frames_uploaded, FRAMES);
        assert_eq!(last.allocated_bytes(), 64 * 48 + 32 * 24 * 2 * 2);
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
    }

    #[test]
    fn invalid_planes_and_sizes_are_rejected() {
        let _gpu = gpu_test_lock();
        let (device, queue) = require_device();
        assert_eq!(
            GpuVideoSurface::new(&device, &queue, 0, 4, TARGET_FORMAT).err(),
            Some(RenderError::ZeroSize {
                width: 0,
                height: 4
            })
        );
        assert!(GpuVideoSurface::new(&device, &queue, u32::MAX, u32::MAX, TARGET_FORMAT).is_err());

        let mut surface = GpuVideoSurface::new(&device, &queue, 4, 4, TARGET_FORMAT).unwrap();
        let (y, u, v) = solid_planes([255, 255, 255], 4, 4, 4, 2);
        for planes in [
            Yuv420pPlanes {
                y: &y,
                u: &u,
                v: &v,
                y_stride: 3,
                u_stride: 2,
                v_stride: 2,
            },
            Yuv420pPlanes {
                y: &y,
                u: &u,
                v: &v,
                y_stride: 4,
                u_stride: 1,
                v_stride: 2,
            },
            Yuv420pPlanes {
                y: &y[..15],
                u: &u,
                v: &v,
                y_stride: 4,
                u_stride: 2,
                v_stride: 2,
            },
            Yuv420pPlanes {
                y: &y,
                u: &u[..1],
                v: &v,
                y_stride: 4,
                u_stride: 2,
                v_stride: 2,
            },
            Yuv420pPlanes {
                y: &y,
                u: &u,
                v: &v[..1],
                y_stride: 4,
                u_stride: 2,
                v_stride: 2,
            },
            Yuv420pPlanes {
                y: &y,
                u: &u,
                v: &v,
                y_stride: usize::MAX,
                u_stride: 2,
                v_stride: 2,
            },
        ] {
            assert!(surface.upload(planes).is_err());
        }
        assert!(surface.resize(0, 4).is_err());
        surface
            .upload(Yuv420pPlanes {
                y: &y,
                u: &u,
                v: &v,
                y_stride: 4,
                u_stride: 2,
                v_stride: 2,
            })
            .unwrap();
    }

    #[test]
    fn scales_gpu_side_to_target_size() {
        let _gpu = gpu_test_lock();
        let (device, queue) = require_device();
        let mut surface = GpuVideoSurface::new(&device, &queue, 4, 4, TARGET_FORMAT).unwrap();
        let (y, u, v) = solid_planes([0, 0, 255], 4, 4, 4, 2);
        surface
            .upload(Yuv420pPlanes {
                y: &y,
                u: &u,
                v: &v,
                y_stride: 4,
                u_stride: 2,
                v_stride: 2,
            })
            .unwrap();
        let rgba = render_readback(&device, &queue, &surface, 9, 5);
        assert_eq!(rgba.len(), 9 * 5 * 4);
        for pixel in 0..45 {
            assert_pixel(&rgba, pixel, [0, 0, 255]);
        }
    }

    struct BenchFrame {
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
    }

    fn bench_frame(width: u32, height: u32, luma: u8, u_value: u8, v_value: u8) -> BenchFrame {
        let chroma_width = width.div_ceil(2) as usize;
        let chroma_height = height.div_ceil(2) as usize;
        BenchFrame {
            y: vec![luma; (width * height) as usize],
            u: vec![u_value; chroma_width * chroma_height],
            v: vec![v_value; chroma_width * chroma_height],
        }
    }

    fn millis(duration: Duration) -> f64 {
        duration.as_secs_f64() * 1000.0
    }

    fn stats_line(stats: DurationStats) -> String {
        format!(
            "p50={:.3}ms p99={:.3}ms",
            millis(stats.p50),
            millis(stats.p99)
        )
    }

    fn bench_gpu_surface(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        width: u32,
        height: u32,
        frames: usize,
    ) -> DurationStats {
        let mut surface =
            GpuVideoSurface::new(device, queue, width, height, TARGET_FORMAT).unwrap();
        // Every plane changes each frame, so the offscreen baseline cannot skip
        // uploads through its unchanged-plane check.
        let even = bench_frame(width, height, 16, 100, 140);
        let odd = bench_frame(width, height, 235, 140, 100);
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("gpu-video-surface-bench-target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TARGET_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let uv_stride = width.div_ceil(2) as usize;
        let mut samples = Vec::with_capacity(frames);
        for index in 0..frames + 4 {
            let frame = if index % 2 == 0 { &even } else { &odd };
            let start = Instant::now();
            surface
                .upload(Yuv420pPlanes {
                    y: &frame.y,
                    u: &frame.u,
                    v: &frame.v,
                    y_stride: width as usize,
                    u_stride: uv_stride,
                    v_stride: uv_stride,
                })
                .unwrap();
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("gpu-video-surface-bench"),
            });
            surface.render(&mut encoder, &view);
            queue.submit(Some(encoder.finish()));
            if index % 16 == 15 {
                let _ = device.poll(wgpu::PollType::Poll);
            }
            let elapsed = start.elapsed();
            if index >= 4 {
                samples.push(elapsed);
            }
        }
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        duration_stats(&samples)
    }

    fn bench_offscreen(width: u32, height: u32, frames: usize) -> DurationStats {
        let renderer = require_offscreen();
        let even = bench_frame(width, height, 16, 100, 140);
        let odd = bench_frame(width, height, 235, 140, 100);
        let uv_stride = width.div_ceil(2) as usize;
        let mut samples = Vec::with_capacity(frames);
        for index in 0..frames + 4 {
            let frame = if index % 2 == 0 { &even } else { &odd };
            let start = Instant::now();
            renderer
                .render_yuv_no_readback(
                    width,
                    height,
                    &frame.y,
                    &frame.u,
                    &frame.v,
                    width as usize,
                    uv_stride,
                    ColorSpace::Bt709Limited,
                )
                .unwrap();
            let elapsed = start.elapsed();
            if index >= 4 {
                samples.push(elapsed);
            }
        }
        // The offscreen renderer has no public drain; a readback waits for the
        // queued 4K work to finish before the device is dropped.
        let _ = renderer.render_yuv(
            2,
            2,
            &[16; 4],
            &[128; 1],
            &[128; 1],
            2,
            1,
            ColorSpace::Bt709Limited,
        );
        duration_stats(&samples)
    }

    #[test]
    fn upload_and_render_timing_1080p_4k() {
        let _gpu = gpu_test_lock();
        let (device, queue) = require_device();
        let frames: usize = std::env::var("NOVA_BENCH_FRAMES")
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|frames| *frames > 0)
            .unwrap_or(24);
        let limit = device.limits().max_texture_dimension_2d;
        for (width, height) in [(1920u32, 1080u32), (3840u32, 2160u32)] {
            if width > limit || height > limit {
                eprintln!("SKIP: {width}x{height} exceeds the device texture limit");
                continue;
            }
            let new = bench_gpu_surface(&device, &queue, width, height, frames);
            let old = bench_offscreen(width, height, frames);
            eprintln!("timing {width}x{height} ({frames} frames, upload+render+submit):");
            eprintln!("  gpu-surface {}", stats_line(new));
            eprintln!("  offscreen   {}", stats_line(old));
            assert!(new.p50 > Duration::ZERO);
            assert!(old.p50 > Duration::ZERO);
        }
    }
}

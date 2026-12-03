//! Surface-free YUV420p -> RGBA8 readback through the existing WGSL shader.
//!
//! No window, surface, winit event loop or display setting is touched: the
//! device is created from a plain adapter, the shader renders into an offscreen
//! texture and the result is copied into a mapped buffer.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::gpu::{plane_dimensions, texture_entry, validate_dimensions, RenderError};

/// Copy rows must be 256-byte aligned; readback is repacked to tight RGBA.
const COPY_ALIGNMENT: u32 = 256;
/// Cap input at 16 M luma samples (64 MiB of RGBA) so bad callers cannot
/// drive an unbounded texture allocation.
const MAX_PIXELS: u32 = 16 * 1024 * 1024;

/// Color interpretation accepted by the offscreen path. The shared shader
/// implements limited-range BT.709 only; other spaces are not silently
/// approximated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorSpace {
    #[default]
    Bt709Limited,
}

/// A wgpu device/queue pair with the YUV pipeline, usable without a surface.
pub struct OffscreenRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniform: wgpu::Buffer,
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
        })
    }

    /// Convert one YUV420p frame into tightly packed RGBA8 (4 bytes per pixel,
    /// no row padding). Chroma dimensions use `div_ceil(2)`, so odd widths and
    /// heights are accepted. Strides are in bytes and may include row padding.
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
        _color: ColorSpace,
    ) -> Result<Vec<u8>, RenderError> {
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
        let tight_y = packed_plane(y, width as usize, height as usize, y_stride)?;
        let tight_u = packed_plane(
            u,
            dims.uv_width as usize,
            dims.uv_height as usize,
            uv_stride,
        )?;
        let tight_v = packed_plane(
            v,
            dims.uv_width as usize,
            dims.uv_height as usize,
            uv_stride,
        )?;

        let planes = [
            self.upload_plane("y", &tight_y, width, height),
            self.upload_plane("u", &tight_u, dims.uv_width, dims.uv_height),
            self.upload_plane("v", &tight_v, dims.uv_width, dims.uv_height),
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
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("yuv-offscreen-bind-group"),
            layout: &self.bind_group_layout,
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
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: self.uniform.as_entire_binding(),
                },
            ],
        });

        let target = self.device.create_texture(&wgpu::TextureDescriptor {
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
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("yuv-offscreen-frame"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("yuv-offscreen-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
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
            pass.set_bind_group(0, &bind_group, &[]);
            pass.draw(0..3, 0..1);
        }

        let row_bytes = width * 4;
        let padded_bytes = row_bytes.div_ceil(COPY_ALIGNMENT) * COPY_ALIGNMENT;
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("yuv-offscreen-readback"),
            size: u64::from(padded_bytes) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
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
                    bytes_per_row: Some(padded_bytes),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit(Some(encoder.finish()));
        self.readback(
            &buffer,
            height as usize,
            row_bytes as usize,
            padded_bytes as usize,
        )
    }

    fn upload_plane(
        &self,
        label: &'static str,
        data: &[u8],
        width: u32,
        height: u32,
    ) -> wgpu::Texture {
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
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
        });
        for layer in 0..2 {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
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
        texture
    }

    fn readback(
        &self,
        buffer: &wgpu::Buffer,
        height: usize,
        row_bytes: usize,
        padded_bytes: usize,
    ) -> Result<Vec<u8>, RenderError> {
        let ready = Arc::new(AtomicBool::new(false));
        let flag = ready.clone();
        buffer.map_async(wgpu::MapMode::Read, .., move |result| {
            if result.is_ok() {
                flag.store(true, Ordering::SeqCst);
            }
        });
        for _ in 0..4 {
            // Bounded wait: a wedged device must not hang the readback call.
            let _ = self.device.poll(wgpu::PollType::Wait {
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
        let mut rgba = Vec::with_capacity(row_bytes * height);
        for row in 0..height {
            let start = row * padded_bytes;
            let bytes = view.get(start..start + row_bytes).ok_or_else(|| {
                RenderError::Other("offscreen readback is shorter than expected".into())
            })?;
            rgba.extend_from_slice(bytes);
        }
        drop(view);
        buffer.unmap();
        Ok(rgba)
    }
}

/// Copy each row out of a possibly padded plane, without trusting the caller's
/// lengths beyond checked arithmetic.
fn packed_plane(
    data: &[u8],
    width: usize,
    height: usize,
    stride: usize,
) -> Result<Vec<u8>, RenderError> {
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
    let mut packed = Vec::with_capacity(width * height);
    for row in 0..height {
        let start = row * stride;
        let bytes = data
            .get(start..start + width)
            .ok_or_else(|| RenderError::InvalidPlane("row exceeds plane length".into()))?;
        packed.extend_from_slice(bytes);
    }
    Ok(packed)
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
}

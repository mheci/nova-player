use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use nova_render::video_surface::GpuVideoSurface;
use nova_render::Yuv420pPlanes;
use wgpu::TextureFormat;

const COPY_ALIGNMENT: u32 = 256;

struct Harness {
    device: wgpu::Device,
    queue: wgpu::Queue,
}

impl Harness {
    fn new() -> Option<Self> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        }))
        .ok()?;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("gpu-readback-test"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            ..Default::default()
        }))
        .ok()?;
        Some(Self { device, queue })
    }

    fn surface(&self, width: u32, height: u32) -> GpuVideoSurface {
        GpuVideoSurface::new(
            &self.device,
            &self.queue,
            width,
            height,
            TextureFormat::Rgba8Unorm,
        )
        .expect("video surface")
    }

    fn readback(&self, surface: &GpuVideoSurface, width: u32, height: u32) -> Vec<u8> {
        let target = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("readback-target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let row_bytes = width * 4;
        let padded = row_bytes.div_ceil(COPY_ALIGNMENT) * COPY_ALIGNMENT;
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback-buffer"),
            size: u64::from(padded) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("readback"),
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
        self.queue.submit(Some(encoder.finish()));

        let ready = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&ready);
        buffer.map_async(wgpu::MapMode::Read, .., move |result| {
            if result.is_ok() {
                flag.store(true, Ordering::SeqCst);
            }
        });
        let _ = self.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(Duration::from_secs(30)),
        });
        assert!(ready.load(Ordering::SeqCst), "readback did not complete");

        let mapped = buffer.get_mapped_range(..).expect("mapped range");
        let mut out = Vec::with_capacity((row_bytes * height) as usize);
        for row in 0..height as usize {
            let start = row * padded as usize;
            out.extend_from_slice(&mapped[start..start + row_bytes as usize]);
        }
        drop(mapped);
        buffer.unmap();
        out
    }

    #[allow(clippy::too_many_arguments)] // test helper mirrors the plane layout
    fn render(
        &self,
        width: u32,
        height: u32,
        y: &[u8],
        y_stride: usize,
        u: &[u8],
        v: &[u8],
        uv_stride: usize,
    ) -> Vec<u8> {
        let mut surface = self.surface(width, height);
        surface
            .upload(Yuv420pPlanes {
                y,
                u,
                v,
                y_stride,
                u_stride: uv_stride,
                v_stride: uv_stride,
            })
            .expect("upload");
        self.readback(&surface, width, height)
    }
}

fn solid(
    yuv: [u8; 3],
    _width: u32,
    height: u32,
    y_stride: usize,
    uv_stride: usize,
) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let chroma_height = height.div_ceil(2) as usize;
    let y = vec![yuv[0]; y_stride * height as usize];
    let u = vec![yuv[1]; uv_stride * chroma_height];
    let v = vec![yuv[2]; uv_stride * chroma_height];
    (y, u, v)
}

fn harness_or_skip(name: &str) -> Option<Harness> {
    let harness = Harness::new();
    if harness.is_none() {
        assert!(
            std::env::var("NOVA_E2E_REQUIRE_GPU").as_deref() != Ok("1"),
            "{name}: NOVA_E2E_REQUIRE_GPU=1 and no GPU adapter is available"
        );
        eprintln!("SKIP: {name}: no GPU adapter for readback test");
    }
    harness
}

fn assert_pixel(rgba: &[u8], pixel: usize, expected: [u8; 3]) {
    let base = pixel * 4;
    for (channel, want) in expected.iter().enumerate() {
        let got = rgba[base + channel];
        assert!(
            got.abs_diff(*want) <= 3,
            "pixel {pixel} channel {channel}: expected {want}, got {got}"
        );
    }
    assert_eq!(rgba[base + 3], 255, "alpha must be opaque");
}

#[test]
fn known_bt709_colors_on_the_gpu() {
    let Some(harness) = harness_or_skip("known_bt709_colors_on_the_gpu") else {
        return;
    };
    for (yuv, rgb) in [
        ([16, 128, 128], [0, 0, 0]),
        ([235, 128, 128], [255, 255, 255]),
        ([63, 102, 240], [255, 0, 0]),
        ([173, 42, 26], [0, 255, 0]),
        ([32, 240, 118], [0, 0, 255]),
    ] {
        let (y, u, v) = solid(yuv, 2, 2, 2, 1);
        let out = harness.render(2, 2, &y, 2, &u, &v, 1);
        assert_eq!(out.len(), 16, "2x2 RGBA");
        assert_pixel(&out, 0, rgb);
        assert_pixel(&out, 3, rgb);
    }
}

#[test]
fn texture_row_zero_is_the_top_of_the_frame() {
    let Some(harness) = harness_or_skip("texture_row_zero_is_the_top_of_the_frame") else {
        return;
    };
    let (width, height) = (4u32, 4u32);
    let mut y = vec![16u8; (width * height) as usize];
    y[..width as usize].fill(235);
    let u = vec![128u8; 4];
    let v = vec![128u8; 4];
    let out = harness.render(width, height, &y, width as usize, &u, &v, 2);
    assert_pixel(&out, 0, [255, 255, 255]);
    assert_pixel(&out, 4, [0, 0, 0]);
}

#[test]
fn odd_dimensions_and_padded_strides_upload_directly() {
    let Some(harness) = harness_or_skip("odd_dimensions_and_padded_strides_upload_directly") else {
        return;
    };
    let (y, u, v) = solid([235, 128, 128], 5, 3, 8, 4);
    let out = harness.render(5, 3, &y, 8, &u, &v, 4);
    assert_eq!(out.len(), 5 * 3 * 4);
    for pixel in 0..15 {
        assert_pixel(&out, pixel, [255, 255, 255]);
    }

    let (y, u, v) = solid([16, 128, 128], 4, 4, 8, 4);
    let out = harness.render(4, 4, &y, 8, &u, &v, 4);
    assert_eq!(out.len(), 4 * 4 * 4);
    for pixel in 0..16 {
        assert_pixel(&out, pixel, [0, 0, 0]);
    }
}

#[test]
fn resize_rebuilds_the_persistent_surface_only_on_source_change() {
    let Some(harness) =
        harness_or_skip("resize_rebuilds_the_persistent_surface_only_on_source_change")
    else {
        return;
    };
    let mut surface = harness.surface(2, 2);
    let (y, u, v) = solid([63, 102, 240], 2, 2, 2, 1);
    surface
        .upload(Yuv420pPlanes {
            y: &y,
            u: &u,
            v: &v,
            y_stride: 2,
            u_stride: 1,
            v_stride: 1,
        })
        .unwrap();
    let out = harness.readback(&surface, 2, 2);
    assert_pixel(&out, 0, [255, 0, 0]);
    assert_eq!(surface.stats().plane_rebuilds, 1);

    surface.resize(6, 4).unwrap();
    let (y, u, v) = solid([32, 240, 118], 6, 4, 6, 3);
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
    let out = harness.readback(&surface, 6, 4);
    assert_eq!(out.len(), 6 * 4 * 4);
    for pixel in 0..24 {
        assert_pixel(&out, pixel, [0, 0, 255]);
    }
    assert_eq!(surface.stats().plane_rebuilds, 2);
    assert_eq!(surface.stats().frames_uploaded, 2);
}

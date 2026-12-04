#![cfg(windows)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nova_d3d11_wgpu::{
    import_nv12, BridgeError, D3d11Nv12Texture, Nv12Frame, Nv12Planes, NV12_TO_RGBA_WGSL,
};

const SOLID_WIDTH: u32 = 64;
const SOLID_HEIGHT: u32 = 64;
const SOLID_Y: u8 = 128;
const SOLID_U: u8 = 100;
const SOLID_V: u8 = 200;

const GRADIENT_WIDTH: u32 = 128;
const GRADIENT_HEIGHT: u32 = 64;

#[test]
fn unaligned_width_is_rejected() {
    assert!(matches!(
        D3d11Nv12Texture::new(96, 48),
        Err(BridgeError::Unsupported(_))
    ));
}

#[test]
fn exported_handle_is_an_nt_handle() {
    let Ok(source) = D3d11Nv12Texture::new(SOLID_WIDTH, SOLID_HEIGHT) else {
        eprintln!("skip: D3D11 NV12 sharing is unavailable on this adapter");
        return;
    };
    assert!(!source.shared_handle().0.is_null());
}

#[test]
fn shared_handle_can_be_reopened() {
    let Ok(source) = D3d11Nv12Texture::new(SOLID_WIDTH, SOLID_HEIGHT) else {
        eprintln!("skip: D3D11 NV12 sharing is unavailable on this adapter");
        return;
    };
    let reopened = source.debug_reopen_shared_handle().unwrap();
    assert_eq!(reopened.width(), source.width());
    assert_eq!(reopened.height(), source.height());
    assert!(!reopened.shared_handle().0.is_null());
}

#[test]
fn solid_nv12_is_sampled_on_the_gpu() {
    let Some((device, queue)) = dx12_device(false) else {
        eprintln!("skip: no DX12 wgpu adapter");
        return;
    };
    let Ok(source) = D3d11Nv12Texture::new(SOLID_WIDTH, SOLID_HEIGHT) else {
        eprintln!("skip: D3D11 NV12 sharing is unavailable on this adapter");
        return;
    };
    let Ok(planes) = import_nv12(&device, &source) else {
        eprintln!("skip: D3D11/D3D12 NV12 sharing is unavailable on this adapter");
        return;
    };
    let harness = FrameHarness::new(device, queue, SOLID_WIDTH, SOLID_HEIGHT);

    source.fill_solid(SOLID_Y, SOLID_U, SOLID_V).unwrap();
    source.signal_decode_done().unwrap();
    let rgba = harness.sample(&planes);

    let expected = expected_rgba_bt709(SOLID_Y, SOLID_U, SOLID_V);
    assert_rgba(&rgba, SOLID_WIDTH, SOLID_HEIGHT, harness.padded, |_, _| {
        expected
    });
    source.wait_for_gpu().unwrap();
}

/// A non-repeating luma gradient plus four distinct chroma quadrants catches
/// wrong-plane addressing, chroma subsampling and row-stride assumptions.
#[test]
fn gradient_nv12_addresses_chroma_and_stride() {
    let Some((device, queue)) = dx12_device(true) else {
        eprintln!("skip: no DX12 wgpu adapter with validation");
        return;
    };
    let Ok(source) = D3d11Nv12Texture::new(GRADIENT_WIDTH, GRADIENT_HEIGHT) else {
        eprintln!("skip: D3D11 NV12 sharing is unavailable on this adapter");
        return;
    };
    let Ok(planes) = import_nv12(&device, &source) else {
        eprintln!("skip: D3D11/D3D12 NV12 sharing is unavailable on this adapter");
        return;
    };
    let harness = FrameHarness::new(device, queue, GRADIENT_WIDTH, GRADIENT_HEIGHT);

    let (luma, chroma) = gradient_pattern();
    source.write_nv12(&luma, &chroma).unwrap();
    source.signal_decode_done().unwrap();
    let rgba = harness.sample(&planes);

    assert_rgba(
        &rgba,
        GRADIENT_WIDTH,
        GRADIENT_HEIGHT,
        harness.padded,
        |x, y| {
            let (u, v) = chroma_at(x, y);
            let y_value = luma[(y * GRADIENT_WIDTH + x) as usize];
            expected_rgba_bt709(y_value, u, v)
        },
    );
    source.wait_for_gpu().unwrap();
}

/// Proves the API ordering: a GPU frame cannot start before a decode signal, a
/// second frame cannot overlap it, the decoder cannot write before waiting for
/// the GPU release, and the second frame observes the write queued after the
/// wait.
#[test]
fn fence_orders_decoder_writes_and_gpu_reads() {
    let Some((device, queue)) = dx12_device(false) else {
        eprintln!("skip: no DX12 wgpu adapter");
        return;
    };
    let Ok(source) = D3d11Nv12Texture::new(GRADIENT_WIDTH, GRADIENT_HEIGHT) else {
        eprintln!("skip: D3D11 NV12 sharing is unavailable on this adapter");
        return;
    };
    let Ok(planes) = import_nv12(&device, &source) else {
        eprintln!("skip: D3D11/D3D12 NV12 sharing is unavailable on this adapter");
        return;
    };
    let harness = FrameHarness::new(device, queue, GRADIENT_WIDTH, GRADIENT_HEIGHT);

    assert!(
        matches!(
            planes.wait_on_gpu(&harness.queue),
            Err(BridgeError::OutOfOrder(_))
        ),
        "a frame must not start before the decoder signals"
    );

    let (luma_a, chroma_a) = gradient_pattern();
    source.write_nv12(&luma_a, &chroma_a).unwrap();
    let decode_a = source.signal_decode_done().unwrap();
    assert!(decode_a > 0);

    let mut frame = planes.wait_on_gpu(&harness.queue).unwrap();
    assert!(
        matches!(
            planes.wait_on_gpu(&harness.queue),
            Err(BridgeError::FrameInFlight)
        ),
        "two aliased-plane frames must not overlap"
    );
    assert!(
        matches!(source.signal_decode_done(), Err(BridgeError::OutOfOrder(_))),
        "decoder must not write while a GPU frame is sampling"
    );
    harness.record_sample(&mut frame);
    frame.release_to_decoder(&harness.queue).unwrap();
    let rgba_a = harness.readback();

    assert!(
        matches!(source.signal_decode_done(), Err(BridgeError::OutOfOrder(_))),
        "decoder must wait for the GPU release before writing again"
    );
    let gpu_a = source.wait_for_gpu().unwrap();
    assert!(gpu_a > decode_a);

    let (luma_b, chroma_b) = inverted_gradient_pattern();
    source.write_nv12(&luma_b, &chroma_b).unwrap();
    let decode_b = source.signal_decode_done().unwrap();
    assert!(
        decode_b > decode_a,
        "decode signal values must be monotonic"
    );
    let rgba_b = harness.sample(&planes);

    assert_rgba(
        &rgba_a,
        GRADIENT_WIDTH,
        GRADIENT_HEIGHT,
        harness.padded,
        |x, y| {
            let (u, v) = chroma_at(x, y);
            expected_rgba_bt709(luma_a[(y * GRADIENT_WIDTH + x) as usize], u, v)
        },
    );
    assert_rgba(
        &rgba_b,
        GRADIENT_WIDTH,
        GRADIENT_HEIGHT,
        harness.padded,
        |x, y| {
            let (u, v) = chroma_at(x, y);
            expected_rgba_bt709(luma_b[(y * GRADIENT_WIDTH + x) as usize], 255 - u, 255 - v)
        },
    );
    source.wait_for_gpu().unwrap();
}

/// The GPU submission must actually block on the decode fence: reserve a decode
/// value, start a frame, prove the readback cannot complete, then signal the
/// fence and prove it does.
#[test]
fn fence_wait_blocks_gpu_before_decode_signal() {
    let Some((device, queue)) = dx12_device(false) else {
        eprintln!("skip: no DX12 wgpu adapter");
        return;
    };
    let Ok(source) = D3d11Nv12Texture::new(GRADIENT_WIDTH, GRADIENT_HEIGHT) else {
        eprintln!("skip: D3D11 NV12 sharing is unavailable on this adapter");
        return;
    };
    let Ok(planes) = import_nv12(&device, &source) else {
        eprintln!("skip: D3D11/D3D12 NV12 sharing is unavailable on this adapter");
        return;
    };
    let harness = FrameHarness::new(device, queue, GRADIENT_WIDTH, GRADIENT_HEIGHT);

    // Warm the compute pipeline and readback path so the negative check below
    // measures the fence, not first-use shader compilation.
    source.fill_solid(64, 128, 128).unwrap();
    source.signal_decode_done().unwrap();
    let _ = harness.sample(&planes);
    source.wait_for_gpu().unwrap();

    let (luma, chroma) = gradient_pattern();
    source.write_nv12(&luma, &chroma).unwrap();
    let held = source.debug_hold_decode_signal().unwrap();
    assert!(held > 0);

    let mut frame = planes.wait_on_gpu(&harness.queue).unwrap();
    harness.record_sample(&mut frame);
    frame.release_to_decoder(&harness.queue).unwrap();

    let ready = harness.map_readback();
    assert!(
        !harness.poll_readback(&ready, Duration::from_millis(250)),
        "GPU work must not run before the decode fence is signalled"
    );
    source.debug_release_decode_signal().unwrap();
    assert!(
        harness.poll_readback(&ready, Duration::from_secs(30)),
        "GPU work must resume after the decode fence is signalled"
    );

    let rgba = harness.take_mapped();
    assert_rgba(
        &rgba,
        GRADIENT_WIDTH,
        GRADIENT_HEIGHT,
        harness.padded,
        |x, y| {
            let (u, v) = chroma_at(x, y);
            expected_rgba_bt709(luma[(y * GRADIENT_WIDTH + x) as usize], u, v)
        },
    );
    source.wait_for_gpu().unwrap();
}

struct FrameHarness {
    device: wgpu::Device,
    queue: wgpu::Queue,
    bind_group_layout: wgpu::BindGroupLayout,
    pipeline: wgpu::ComputePipeline,
    output: wgpu::Texture,
    readback: wgpu::Buffer,
    padded: u32,
    width: u32,
    height: u32,
}

impl FrameHarness {
    fn new(device: wgpu::Device, queue: wgpu::Queue, width: u32, height: u32) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nv12-to-rgba"),
            source: wgpu::ShaderSource::Wgsl(NV12_TO_RGBA_WGSL.into()),
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nv12-bindings"),
            entries: &[plane_binding(0), plane_binding(1), output_binding(2)],
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("nv12-to-rgba"),
            layout: Some(
                &device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("nv12-layout"),
                    bind_group_layouts: &[Some(&bind_group_layout)],
                    immediate_size: 0,
                }),
            ),
            module: &shader,
            entry_point: Some("nv12_to_rgba"),
            compilation_options: Default::default(),
            cache: None,
        });
        let output = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("nv12-rgba-output"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let padded = (width * 4).div_ceil(256) * 256;
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nv12-readback"),
            size: (padded * height) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        Self {
            device,
            queue,
            bind_group_layout,
            pipeline,
            output,
            readback,
            padded,
            width,
            height,
        }
    }

    fn sample(&self, planes: &Nv12Planes) -> Vec<u8> {
        planes
            .sample_frame(&self.queue, |encoder, luma, chroma| {
                self.record_sample_into(encoder, luma, chroma);
            })
            .unwrap();
        self.readback()
    }

    fn record_sample(&self, frame: &mut Nv12Frame<'_>) {
        let luma = frame.luma().clone();
        let chroma = frame.chroma().clone();
        self.record_sample_into(frame.encoder(), &luma, &chroma);
    }

    fn record_sample_into(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        luma: &wgpu::TextureView,
        chroma: &wgpu::TextureView,
    ) {
        let output_view = self.output.create_view(&Default::default());
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nv12-frame"),
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(luma),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(chroma),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&output_view),
                },
            ],
        });
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bind_group, &[]);
            pass.dispatch_workgroups(self.width / 8, self.height / 8, 1);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.output,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.padded),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );
    }

    fn readback(&self) -> Vec<u8> {
        let ready = self.map_readback();
        assert!(
            self.poll_readback(&ready, Duration::from_secs(30)),
            "readback did not complete"
        );
        self.take_mapped()
    }

    fn map_readback(&self) -> Arc<AtomicBool> {
        let ready = Arc::new(AtomicBool::new(false));
        let flag = ready.clone();
        self.readback
            .map_async(wgpu::MapMode::Read, .., move |result| {
                flag.store(result.is_ok(), Ordering::SeqCst);
            });
        ready
    }

    fn poll_readback(&self, ready: &AtomicBool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            // Non-blocking poll: a blocking wait would deadlock when the GPU
            // submission is intentionally parked behind an unsignalled fence.
            let _ = self.device.poll(wgpu::PollType::Poll);
            if ready.load(Ordering::SeqCst) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn take_mapped(&self) -> Vec<u8> {
        let view = self.readback.get_mapped_range(..).unwrap();
        let mut pixels = Vec::with_capacity((self.width * 4 * self.height) as usize);
        for row in 0..self.height as usize {
            let start = row * self.padded as usize;
            pixels.extend_from_slice(&view[start..start + self.width as usize * 4]);
        }
        drop(view);
        self.readback.unmap();
        pixels
    }
}

fn plane_binding(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn output_binding(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format: wgpu::TextureFormat::Rgba8Unorm,
            view_dimension: wgpu::TextureViewDimension::D2,
        },
        count: None,
    }
}

fn gradient_pattern() -> (Vec<u8>, Vec<u8>) {
    let mut luma = vec![0u8; (GRADIENT_WIDTH * GRADIENT_HEIGHT) as usize];
    for y in 0..GRADIENT_HEIGHT {
        for x in 0..GRADIENT_WIDTH {
            luma[(y * GRADIENT_WIDTH + x) as usize] = 16 + ((x * 3 + y * 5) % 200) as u8;
        }
    }
    let cw = GRADIENT_WIDTH / 2;
    let ch = GRADIENT_HEIGHT / 2;
    let quads = [(64u8, 192u8), (192, 64), (32, 224), (224, 32)];
    let mut chroma = vec![0u8; (cw * ch * 2) as usize];
    for cy in 0..ch {
        for cx in 0..cw {
            let quadrant = quadrant_of(cx, cy, cw, ch);
            let (u, v) = quads[quadrant];
            let index = ((cy * cw + cx) * 2) as usize;
            chroma[index] = u;
            chroma[index + 1] = v;
        }
    }
    (luma, chroma)
}

fn inverted_gradient_pattern() -> (Vec<u8>, Vec<u8>) {
    let (luma, mut chroma) = gradient_pattern();
    let luma = luma.iter().map(|value| 235 - value).collect();
    for pair in chroma.chunks_mut(2) {
        pair[0] = 255 - pair[0];
        pair[1] = 255 - pair[1];
    }
    (luma, chroma)
}

fn quadrant_of(cx: u32, cy: u32, cw: u32, ch: u32) -> usize {
    (cx >= cw / 2) as usize + 2 * (cy >= ch / 2) as usize
}

fn chroma_at(x: u32, y: u32) -> (u8, u8) {
    let cw = GRADIENT_WIDTH / 2;
    let ch = GRADIENT_HEIGHT / 2;
    let quads = [(64u8, 192u8), (192, 64), (32, 224), (224, 32)];
    quads[quadrant_of(x / 2, y / 2, cw, ch)]
}

fn expected_rgba_bt709(y: u8, u: u8, v: u8) -> [u8; 3] {
    let y = y as f32 / 255.0;
    let u = u as f32 / 255.0;
    let v = v as f32 / 255.0;
    let luma = (y - 16.0 / 255.0) * (255.0 / 219.0);
    let cb = (u - 128.0 / 255.0) * (255.0 / 224.0);
    let cr = (v - 128.0 / 255.0) * (255.0 / 224.0);
    let rgb = [
        luma + 1.5748 * cr,
        luma - 0.1873 * cb - 0.4681 * cr,
        luma + 1.8556 * cb,
    ];
    rgb.map(|value| (value.clamp(0.0, 1.0) * 255.0).round() as u8)
}

fn assert_rgba(
    rgba: &[u8],
    width: u32,
    height: u32,
    padded: u32,
    expected: impl Fn(u32, u32) -> [u8; 3],
) {
    for y in 0..height {
        for x in 0..width {
            let start = (y * padded + x * 4) as usize;
            let wanted = expected(x, y);
            for channel in 0..3 {
                let delta = rgba[start + channel].abs_diff(wanted[channel]);
                assert!(
                    delta <= 2,
                    "pixel ({x}, {y}) channel {channel}: got {} expected {}",
                    rgba[start + channel],
                    wanted[channel]
                );
            }
            assert_eq!(rgba[start + 3], 255);
        }
    }
}

fn dx12_device(validation: bool) -> Option<(wgpu::Device, wgpu::Queue)> {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::DX12;
    if validation {
        descriptor.flags = wgpu::InstanceFlags::VALIDATION | wgpu::InstanceFlags::DEBUG;
    }
    let instance = wgpu::Instance::new(descriptor);
    let adapter = pollster::block_on(instance.request_adapter(&Default::default())).ok()?;
    assert_eq!(adapter.get_info().backend, wgpu::Backend::Dx12);
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    Some((device, queue))
}

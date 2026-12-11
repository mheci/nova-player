#![cfg(windows)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use nova_d3d11_wgpu::{
    import_nv12, import_surface, pack_p010_sample, BridgeError, Colorimetry, D3d11Nv12Texture,
    D3d11VideoSurface, HwVideoBridge, Nv12Frame, Nv12Planes, SurfacePixelFormat, VideoPlanes,
    YuvShaderParams, ZeroCopyFrameDescriptor, ZeroCopyFrameImporter, NV12_TO_RGBA_WGSL,
    YUV_TO_RGBA_WGSL,
};

fn gpu_test_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

const SOLID_WIDTH: u32 = 64;
const SOLID_HEIGHT: u32 = 64;
const SOLID_Y: u8 = 128;
const SOLID_U: u8 = 100;
const SOLID_V: u8 = 200;

const GRADIENT_WIDTH: u32 = 128;
const GRADIENT_HEIGHT: u32 = 64;

#[test]
fn zero_dimensions_are_rejected_and_non_64_aligned_is_padded() {
    assert!(matches!(
        D3d11Nv12Texture::new(0, 48),
        Err(BridgeError::InvalidDimensions)
    ));
    assert!(matches!(
        D3d11Nv12Texture::new(96, 0),
        Err(BridgeError::InvalidDimensions)
    ));
    let Ok(surface) = D3d11Nv12Texture::new(96, 48) else {
        eprintln!("skip: D3D11 NV12 sharing is unavailable on this adapter");
        return;
    };
    assert_eq!(surface.display_width(), 96);
    assert_eq!(surface.display_height(), 48);
    assert_eq!(surface.coded_width(), 128);
    assert_eq!(surface.coded_height(), 48);
    assert!(surface.dimensions().is_cropped());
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
    let Some((device, queue)) = dx12_device(false, wgpu::Features::empty()) else {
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
    assert_rgba(&rgba, SOLID_WIDTH, SOLID_HEIGHT, |_, _| expected);
    source.wait_for_gpu().unwrap();
}

/// A non-repeating luma gradient plus four distinct chroma quadrants catches
/// wrong-plane addressing, chroma subsampling and row-stride assumptions.
#[test]
fn gradient_nv12_addresses_chroma_and_stride() {
    let Some((device, queue)) = dx12_device(true, wgpu::Features::empty()) else {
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

    let (luma, chroma) = gradient_pattern_for(GRADIENT_WIDTH, GRADIENT_HEIGHT);
    source.write_nv12(&luma, &chroma).unwrap();
    source.signal_decode_done().unwrap();
    let rgba = harness.sample(&planes);

    assert_rgba(&rgba, GRADIENT_WIDTH, GRADIENT_HEIGHT, |x, y| {
        let (u, v) = chroma_at_for(x, y, GRADIENT_WIDTH, GRADIENT_HEIGHT);
        let y_value = luma[(y * GRADIENT_WIDTH + x) as usize];
        expected_rgba_bt709(y_value, u, v)
    });
    source.wait_for_gpu().unwrap();
}

/// Proves arbitrary non-64-aligned NV12 resolutions (`96x48`, `854x480`,
/// `1366x768`) zero-copy cleanly without green/garbage padding bleeding into
/// visible output pixels.
#[test]
fn non_64_aligned_nv12_crops_cleanly_with_zero_padding_bleed() {
    let Some((device, queue)) = dx12_device(true, wgpu::Features::empty()) else {
        eprintln!("skip: no DX12 wgpu adapter with validation");
        return;
    };
    for (dw, dh, expected_cw) in [(96u32, 48u32, 128u32), (854, 480, 896), (1366, 768, 1408)] {
        let Ok(source) = D3d11Nv12Texture::new(dw, dh) else {
            eprintln!("skip: D3D11 NV12 sharing unavailable for {dw}x{dh}");
            return;
        };
        assert_eq!(source.display_width(), dw);
        assert_eq!(source.display_height(), dh);
        assert_eq!(source.coded_width(), expected_cw);

        let Ok(planes) = import_nv12(&device, &source) else {
            eprintln!("skip: D3D11/D3D12 NV12 import unavailable for {dw}x{dh}");
            return;
        };
        assert_eq!(planes.display_width(), dw);
        assert_eq!(planes.coded_width(), expected_cw);

        let (luma, chroma) = gradient_pattern_for(dw, dh);
        // Inject bright-green sentinel (Y=235, U=16, V=16) into the padding margin.
        source
            .debug_write_nv12_with_padding(&luma, &chroma, 235, 16, 16)
            .unwrap();
        source.signal_decode_done().unwrap();

        let harness = UnifiedHarness::new(
            device.clone(),
            queue.clone(),
            planes.dimensions(),
            SurfacePixelFormat::Nv12,
            Colorimetry::BT709_LIMITED,
        );
        let rgba = harness.sample(&planes);

        assert_rgba(&rgba, dw, dh, |x, y| {
            let (u, v) = chroma_at_for(x, y, dw, dh);
            let y_value = luma[(y * dw + x) as usize];
            expected_rgba_bt709(y_value, u, v)
        });
        source.wait_for_gpu().unwrap();
    }
}

/// Verifies 10-bit `P010` (`R16Unorm` Y + `Rg16Unorm` UV) zero-copy import for
/// a non-64-aligned `854x480` surface with bright-green padding sentinel and
/// D3D12 validation enabled.
#[test]
fn p010_10bit_non_64_aligned_bt709_zero_copy_roundtrip() {
    let Some((device, queue)) = dx12_device(true, wgpu::Features::TEXTURE_FORMAT_16BIT_NORM) else {
        eprintln!("skip: DX12 wgpu adapter lacks TEXTURE_FORMAT_16BIT_NORM");
        return;
    };
    let (dw, dh) = (854u32, 480u32);
    let Ok(source) = D3d11VideoSurface::new(dw, dh, SurfacePixelFormat::P010) else {
        eprintln!("skip: D3D11 P010 sharing unavailable on this adapter");
        return;
    };
    assert_eq!(source.format(), SurfacePixelFormat::P010);
    assert_eq!(source.coded_width(), 896);
    assert_eq!(source.display_width(), dw);

    let Ok(planes) = import_surface(&device, &source) else {
        eprintln!("skip: D3D11/D3D12 P010 zero-copy import unavailable");
        return;
    };
    assert_eq!(planes.format(), SurfacePixelFormat::P010);
    assert_eq!(planes.display_width(), dw);
    assert_eq!(planes.coded_width(), 896);

    let (luma_10, chroma_10) = gradient_pattern_10bit(dw, dh);
    let luma_p010: Vec<u16> = luma_10.iter().map(|&v| pack_p010_sample(v)).collect();
    let chroma_p010: Vec<u16> = chroma_10.iter().map(|&v| pack_p010_sample(v)).collect();
    // Bright-green 10-bit sentinel in padding columns [854..896].
    source
        .debug_write_p010_with_padding(&luma_p010, &chroma_p010, 940, 64, 64)
        .unwrap();
    source.signal_decode_done().unwrap();

    let harness = UnifiedHarness::new(
        device,
        queue,
        planes.dimensions(),
        SurfacePixelFormat::P010,
        Colorimetry::BT709_LIMITED,
    );
    let rgba = harness.sample(&planes);

    assert_rgba(&rgba, dw, dh, |x, y| {
        let (u10, v10) = chroma_at_10bit(x, y, dw, dh);
        let y10 = luma_10[(y * dw + x) as usize];
        expected_rgba_10bit_bt709(y10, u10, v10)
    });
    source.wait_for_gpu().unwrap();
}

/// Verifies 10-bit `P010` HDR10 (`BT.2020` NCL + SMPTE ST 2084 `PQ` tone map)
/// on a non-64-aligned `1366x768` surface with zero padding bleed.
#[test]
fn p010_10bit_bt2020_pq_hdr10_zero_copy_roundtrip() {
    let Some((device, queue)) = dx12_device(false, wgpu::Features::TEXTURE_FORMAT_16BIT_NORM)
    else {
        eprintln!("skip: DX12 wgpu adapter lacks TEXTURE_FORMAT_16BIT_NORM");
        return;
    };
    let (dw, dh) = (1366u32, 768u32);
    let Ok(source) = D3d11VideoSurface::new(dw, dh, SurfacePixelFormat::P010) else {
        eprintln!("skip: D3D11 P010 sharing unavailable on this adapter");
        return;
    };
    let Ok(planes) = import_surface(&device, &source) else {
        eprintln!("skip: D3D11/D3D12 P010 zero-copy import unavailable");
        return;
    };

    // 10-bit limited-range PQ mid-grey (~203 cd/m2 reference white is PQ code ~0.58 -> Y10 ~572).
    let (y10, u10, v10) = (572u16, 512u16, 512u16);
    let luma_p010 = vec![pack_p010_sample(y10); (dw * dh) as usize];
    let chroma_p010 =
        [pack_p010_sample(u10), pack_p010_sample(v10)].repeat(((dw / 2) * (dh / 2)) as usize);
    source
        .debug_write_p010_with_padding(&luma_p010, &chroma_p010, 940, 64, 64)
        .unwrap();
    source.signal_decode_done().unwrap();

    let harness = UnifiedHarness::new(
        device,
        queue,
        planes.dimensions(),
        SurfacePixelFormat::P010,
        Colorimetry::BT2020_PQ,
    );
    let rgba = harness.sample(&planes);

    let expected = expected_rgba_10bit_bt2020_pq(y10, u10, v10);
    // Reference white (~203 nits) tone-maps to a bright neutral grey well above mid-black.
    assert!(
        expected[0] > 180 && expected[0] < 245,
        "unexpected PQ ref white: {expected:?}"
    );
    assert_rgba(&rgba, dw, dh, |_, _| expected);
    source.wait_for_gpu().unwrap();
}

/// Verifies importing a `P010` surface on a wgpu device created without
/// `TEXTURE_FORMAT_16BIT_NORM` fails gracefully with `BridgeError::Unsupported`.
#[test]
fn p010_import_requires_16bit_norm_feature() {
    let Some((device, _queue)) = dx12_device(false, wgpu::Features::empty()) else {
        eprintln!("skip: no DX12 wgpu adapter");
        return;
    };
    let Ok(source) = D3d11VideoSurface::new(128, 64, SurfacePixelFormat::P010) else {
        eprintln!("skip: D3D11 P010 sharing unavailable");
        return;
    };
    assert!(matches!(
        import_surface(&device, &source),
        Err(BridgeError::Unsupported(_))
    ));
}

/// Verifies monotonic cross-API `ID3D11Fence`/`ID3D12Fence` synchronization on
/// a 10-bit `P010` surface across two consecutive frames.
#[test]
fn p010_fence_orders_writes_and_reads() {
    let Some((device, queue)) = dx12_device(false, wgpu::Features::TEXTURE_FORMAT_16BIT_NORM)
    else {
        eprintln!("skip: DX12 wgpu adapter lacks TEXTURE_FORMAT_16BIT_NORM");
        return;
    };
    let (dw, dh) = (96u32, 48u32);
    let Ok(source) = D3d11VideoSurface::new(dw, dh, SurfacePixelFormat::P010) else {
        eprintln!("skip: D3D11 P010 sharing unavailable");
        return;
    };
    let Ok(planes) = import_surface(&device, &source) else {
        eprintln!("skip: D3D11/D3D12 P010 import unavailable");
        return;
    };
    let harness = UnifiedHarness::new(
        device,
        queue,
        planes.dimensions(),
        SurfacePixelFormat::P010,
        Colorimetry::BT709_LIMITED,
    );

    assert!(matches!(
        planes.wait_on_gpu(&harness.queue),
        Err(BridgeError::OutOfOrder(_))
    ));

    source.fill_solid_p010(256, 512, 512).unwrap();
    let d1 = source.signal_decode_done().unwrap();
    let rgba1 = harness.sample(&planes);
    assert!(matches!(
        source.signal_decode_done(),
        Err(BridgeError::OutOfOrder(_))
    ));
    let g1 = source.wait_for_gpu().unwrap();
    assert!(g1 > d1);

    source.fill_solid_p010(768, 512, 512).unwrap();
    let d2 = source.signal_decode_done().unwrap();
    assert!(d2 > g1);
    let rgba2 = harness.sample(&planes);
    source.wait_for_gpu().unwrap();

    let exp1 = expected_rgba_10bit_bt709(256, 512, 512);
    let exp2 = expected_rgba_10bit_bt709(768, 512, 512);
    assert_rgba(&rgba1, dw, dh, |_, _| exp1);
    assert_rgba(&rgba2, dw, dh, |_, _| exp2);
}

/// Proves the API ordering: a GPU frame cannot start before a decode signal, a
/// second frame cannot overlap it, the decoder cannot write before waiting for
/// the GPU release, and the second frame observes the write queued after the
/// wait.
#[test]
fn fence_orders_decoder_writes_and_gpu_reads() {
    let Some((device, queue)) = dx12_device(false, wgpu::Features::empty()) else {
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

    let (luma_a, chroma_a) = gradient_pattern_for(GRADIENT_WIDTH, GRADIENT_HEIGHT);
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

    let (luma_b, chroma_b) = inverted_gradient_pattern_for(GRADIENT_WIDTH, GRADIENT_HEIGHT);
    source.write_nv12(&luma_b, &chroma_b).unwrap();
    let decode_b = source.signal_decode_done().unwrap();
    assert!(
        decode_b > decode_a,
        "decode signal values must be monotonic"
    );
    let rgba_b = harness.sample(&planes);

    assert_rgba(&rgba_a, GRADIENT_WIDTH, GRADIENT_HEIGHT, |x, y| {
        let (u, v) = chroma_at_for(x, y, GRADIENT_WIDTH, GRADIENT_HEIGHT);
        expected_rgba_bt709(luma_a[(y * GRADIENT_WIDTH + x) as usize], u, v)
    });
    assert_rgba(&rgba_b, GRADIENT_WIDTH, GRADIENT_HEIGHT, |x, y| {
        let (u, v) = chroma_at_for(x, y, GRADIENT_WIDTH, GRADIENT_HEIGHT);
        expected_rgba_bt709(luma_b[(y * GRADIENT_WIDTH + x) as usize], 255 - u, 255 - v)
    });
    source.wait_for_gpu().unwrap();
}

/// The GPU submission must actually block on the decode fence: reserve a decode
/// value, start a frame, prove the readback cannot complete, then signal the
/// fence and prove it does.
#[test]
fn fence_wait_blocks_gpu_before_decode_signal() {
    let Some((device, queue)) = dx12_device(false, wgpu::Features::empty()) else {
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

    let (luma, chroma) = gradient_pattern_for(GRADIENT_WIDTH, GRADIENT_HEIGHT);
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
    assert_rgba(&rgba, GRADIENT_WIDTH, GRADIENT_HEIGHT, |x, y| {
        let (u, v) = chroma_at_for(x, y, GRADIENT_WIDTH, GRADIENT_HEIGHT);
        expected_rgba_bt709(luma[(y * GRADIENT_WIDTH + x) as usize], u, v)
    });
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
            pass.dispatch_workgroups(self.width.div_ceil(8), self.height.div_ceil(8), 1);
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

struct UnifiedHarness {
    device: wgpu::Device,
    queue: wgpu::Queue,
    bind_group_layout: wgpu::BindGroupLayout,
    pipeline: wgpu::ComputePipeline,
    uniform: wgpu::Buffer,
    output: wgpu::Texture,
    readback: wgpu::Buffer,
    padded: u32,
    width: u32,
    height: u32,
}

impl UnifiedHarness {
    fn new(
        device: wgpu::Device,
        queue: wgpu::Queue,
        dimensions: nova_d3d11_wgpu::SurfaceDimensions,
        format: SurfacePixelFormat,
        colorimetry: Colorimetry,
    ) -> Self {
        let width = dimensions.display_width;
        let height = dimensions.display_height;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("yuv-to-rgba"),
            source: wgpu::ShaderSource::Wgsl(YUV_TO_RGBA_WGSL.into()),
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("yuv-bindings"),
            entries: &[
                plane_binding(0),
                plane_binding(1),
                output_binding(2),
                uniform_binding(3),
            ],
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("yuv-to-rgba"),
            layout: Some(
                &device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("yuv-layout"),
                    bind_group_layouts: &[Some(&bind_group_layout)],
                    immediate_size: 0,
                }),
            ),
            module: &shader,
            entry_point: Some("yuv_to_rgba"),
            compilation_options: Default::default(),
            cache: None,
        });
        let params = colorimetry.to_shader_params(dimensions, format);
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("yuv-params"),
            size: YuvShaderParams::BYTE_SIZE as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&uniform, 0, &params.to_bytes());
        let output = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("yuv-rgba-output"),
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
            label: Some("yuv-readback"),
            size: (padded * height) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        Self {
            device,
            queue,
            bind_group_layout,
            pipeline,
            uniform,
            output,
            readback,
            padded,
            width,
            height,
        }
    }

    fn sample(&self, planes: &VideoPlanes) -> Vec<u8> {
        planes
            .sample_frame(&self.queue, |encoder, luma, chroma| {
                let output_view = self.output.create_view(&Default::default());
                let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("yuv-frame"),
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
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: self.uniform.as_entire_binding(),
                        },
                    ],
                });
                {
                    let mut pass = encoder.begin_compute_pass(&Default::default());
                    pass.set_pipeline(&self.pipeline);
                    pass.set_bind_group(0, &bind_group, &[]);
                    pass.dispatch_workgroups(self.width.div_ceil(8), self.height.div_ceil(8), 1);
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
            })
            .unwrap();

        let ready = Arc::new(AtomicBool::new(false));
        let flag = ready.clone();
        self.readback
            .map_async(wgpu::MapMode::Read, .., move |result| {
                flag.store(result.is_ok(), Ordering::SeqCst);
            });
        let deadline = Instant::now() + Duration::from_secs(30);
        while !ready.load(Ordering::SeqCst) {
            let _ = self.device.poll(wgpu::PollType::Poll);
            assert!(Instant::now() < deadline, "readback timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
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

fn uniform_binding(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn gradient_pattern_for(width: u32, height: u32) -> (Vec<u8>, Vec<u8>) {
    let mut luma = vec![0u8; (width * height) as usize];
    for y in 0..height {
        for x in 0..width {
            luma[(y * width + x) as usize] = 16 + ((x * 3 + y * 5) % 200) as u8;
        }
    }
    let cw = width.div_ceil(2);
    let ch = height.div_ceil(2);
    let quads = [(64u8, 192u8), (192, 64), (32, 224), (224, 32)];
    let mut chroma = vec![0u8; (cw * ch * 2) as usize];
    for cy in 0..ch {
        for cx in 0..cw {
            let (u, v) = quads[quadrant_of(cx, cy, cw, ch)];
            let index = ((cy * cw + cx) * 2) as usize;
            chroma[index] = u;
            chroma[index + 1] = v;
        }
    }
    (luma, chroma)
}

fn inverted_gradient_pattern_for(width: u32, height: u32) -> (Vec<u8>, Vec<u8>) {
    let (luma, mut chroma) = gradient_pattern_for(width, height);
    let luma = luma.iter().map(|value| 235 - value).collect();
    for pair in chroma.chunks_mut(2) {
        pair[0] = 255 - pair[0];
        pair[1] = 255 - pair[1];
    }
    (luma, chroma)
}

fn gradient_pattern_10bit(width: u32, height: u32) -> (Vec<u16>, Vec<u16>) {
    let mut luma = vec![0u16; (width * height) as usize];
    for y in 0..height {
        for x in 0..width {
            luma[(y * width + x) as usize] = 64 + ((x * 7 + y * 11) % 800) as u16;
        }
    }
    let cw = width.div_ceil(2);
    let ch = height.div_ceil(2);
    let quads = [(256u16, 768u16), (768, 256), (128, 896), (896, 128)];
    let mut chroma = vec![0u16; (cw * ch * 2) as usize];
    for cy in 0..ch {
        for cx in 0..cw {
            let (u, v) = quads[quadrant_of(cx, cy, cw, ch)];
            let index = ((cy * cw + cx) * 2) as usize;
            chroma[index] = u;
            chroma[index + 1] = v;
        }
    }
    (luma, chroma)
}

fn quadrant_of(cx: u32, cy: u32, cw: u32, ch: u32) -> usize {
    (cx >= cw / 2) as usize + 2 * (cy >= ch / 2) as usize
}

fn chroma_at_for(x: u32, y: u32, width: u32, height: u32) -> (u8, u8) {
    let cw = width.div_ceil(2);
    let ch = height.div_ceil(2);
    let quads = [(64u8, 192u8), (192, 64), (32, 224), (224, 32)];
    quads[quadrant_of(x / 2, y / 2, cw, ch)]
}

fn chroma_at_10bit(x: u32, y: u32, width: u32, height: u32) -> (u16, u16) {
    let cw = width.div_ceil(2);
    let ch = height.div_ceil(2);
    let quads = [(256u16, 768u16), (768, 256), (128, 896), (896, 128)];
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

fn expected_rgba_10bit_bt709(y10: u16, u10: u16, v10: u16) -> [u8; 3] {
    let luma = (y10 as f32 - 64.0) / 876.0;
    let cb = (u10 as f32 - 512.0) / 896.0;
    let cr = (v10 as f32 - 512.0) / 896.0;
    let rgb = [
        luma + 1.5748 * cr,
        luma - 0.1873 * cb - 0.4681 * cr,
        luma + 1.8556 * cb,
    ];
    rgb.map(|value| (value.clamp(0.0, 1.0) * 255.0).round() as u8)
}

fn expected_rgba_10bit_bt2020_pq(y10: u16, u10: u16, v10: u16) -> [u8; 3] {
    let y = (y10 as f32 - 64.0) / 876.0;
    let cb = (u10 as f32 - 512.0) / 896.0;
    let cr = (v10 as f32 - 512.0) / 896.0;
    let nonlinear = [
        y + 1.4746 * cr,
        y - 0.16455 * cb - 0.57135 * cr,
        y + 1.8814 * cb,
    ];
    let pq = |e: f32| -> f32 {
        let m1 = 2610.0_f32 / 16384.0;
        let m2 = 2523.0_f32 / 32.0;
        let c1 = 3424.0_f32 / 4096.0;
        let c2 = 2413.0_f32 / 128.0;
        let c3 = 2392.0_f32 / 128.0;
        let p = e.clamp(0.0, 1.0).powf(1.0 / m2);
        10000.0 * ((p - c1).max(0.0) / (c2 - c3 * p)).powf(1.0 / m1)
    };
    let nits = nonlinear.map(pq);
    let lum = (nits[0] * 0.2627 + nits[1] * 0.6780 + nits[2] * 0.0593).max(0.0);
    let tm = 1.0 - (-8.0 * lum / 1000.0).exp();
    let scale = tm / lum.max(1e-6);
    let m = nits.map(|c| c * scale);
    let bt709 = [
        1.6605 * m[0] - 0.5876 * m[1] - 0.0728 * m[2],
        -0.1246 * m[0] + 1.1329 * m[1] - 0.0083 * m[2],
        -0.0182 * m[0] - 0.1006 * m[1] + 1.1187 * m[2],
    ];
    let srgb = |v: f32| -> u8 {
        let x = v.clamp(0.0, 1.0);
        let enc = if x <= 0.0031308 {
            12.92 * x
        } else {
            1.055 * x.powf(1.0 / 2.4) - 0.055
        };
        (enc.clamp(0.0, 1.0) * 255.0).round() as u8
    };
    bt709.map(srgb)
}

fn assert_rgba(rgba: &[u8], width: u32, height: u32, expected: impl Fn(u32, u32) -> [u8; 3]) {
    assert_eq!(rgba.len(), (width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let start = ((y * width + x) * 4) as usize;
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

fn dx12_device(
    validation: bool,
    required_features: wgpu::Features,
) -> Option<(wgpu::Device, wgpu::Queue)> {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::DX12;
    if validation {
        descriptor.flags = wgpu::InstanceFlags::VALIDATION | wgpu::InstanceFlags::DEBUG;
    }
    let instance = wgpu::Instance::new(descriptor);
    let adapter = pollster::block_on(instance.request_adapter(&Default::default())).ok()?;
    assert_eq!(adapter.get_info().backend, wgpu::Backend::Dx12);
    if !adapter.features().contains(required_features) {
        return None;
    }
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("nova-d3d11-wgpu-test"),
        required_features,
        ..Default::default()
    }))
    .ok()?;
    Some((device, queue))
}

fn readback_rgba_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    width: u32,
    height: u32,
) -> Vec<u8> {
    let row_bytes = width * 4;
    let padded = row_bytes.div_ceil(256) * 256;
    let buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("bridge-test-readback"),
        size: u64::from(padded) * u64::from(height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("bridge-test-copy"),
    });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buf,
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

    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    buf.map_async(wgpu::MapMode::Read, .., move |res| {
        if res.is_ok() {
            flag.store(true, Ordering::SeqCst);
        }
    });
    let _ = device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(Duration::from_secs(10)),
    });
    assert!(done.load(Ordering::SeqCst), "readback timed out");
    let mapped = buf.get_mapped_range(..).expect("mapped readback range");
    let mut out = Vec::with_capacity((row_bytes * height) as usize);
    for row in 0..height as usize {
        let start = row * padded as usize;
        out.extend_from_slice(&mapped[start..start + row_bytes as usize]);
    }
    drop(mapped);
    buf.unmap();
    out
}

#[test]
fn hw_video_bridge_imports_cropped_nv12_caches_handle_and_tracks_fence() {
    let _gpu = gpu_test_lock();
    let Some((device, queue)) = dx12_device(false, wgpu::Features::empty()) else {
        eprintln!("skip: no DX12 wgpu adapter");
        return;
    };
    let Ok(surface) = D3d11VideoSurface::new(854, 480, SurfacePixelFormat::Nv12) else {
        eprintln!("skip: D3D11 NV12 sharing unavailable");
        return;
    };
    let Ok(mut bridge) = HwVideoBridge::new(device.clone(), queue.clone()) else {
        eprintln!("skip: HwVideoBridge unsupported on this adapter");
        return;
    };

    // Frame 1: solid NV12 color with cropped 854x480 visible inside 896x480 coded.
    surface.fill_solid_nv12(SOLID_Y, SOLID_U, SOLID_V).unwrap();
    let f1 = surface.signal_decode_done().unwrap();
    let desc1 =
        ZeroCopyFrameDescriptor::from_d3d11_surface(&surface, f1, 100, Colorimetry::BT709_LIMITED)
            .unwrap();
    let (tex1, consumer_fence1) = bridge.import_and_convert_rgba(&desc1).unwrap();
    assert_eq!(tex1.width(), 854);
    assert_eq!(tex1.height(), 480);
    assert!(consumer_fence1 > f1);
    let rgba1 = readback_rgba_texture(&device, &queue, tex1, 854, 480);
    let expected1 = expected_rgba_bt709(SOLID_Y, SOLID_U, SOLID_V);
    assert_rgba(&rgba1, 854, 480, |_, _| expected1);
    assert_eq!(bridge.stats().imports, 1);
    assert_eq!(bridge.stats().cache_hits, 0);
    assert_eq!(bridge.stats().frames_converted, 1);

    // Wait on GPU completion before updating the surface for frame 2 (reusing cached import).
    let _ = device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(Duration::from_secs(10)),
    });
    surface.fill_solid_nv12(200, 128, 128).unwrap();
    let f2 = surface.debug_release_decode_signal().unwrap();
    // Advance fence past consumer_fence1 so timeline stays strictly monotonic.
    let f2 = if f2 <= consumer_fence1 {
        surface.debug_release_decode_signal().unwrap()
    } else {
        f2
    };
    let desc2 =
        ZeroCopyFrameDescriptor::from_d3d11_surface(&surface, f2, 200, Colorimetry::BT709_LIMITED)
            .unwrap();
    let (tex2, consumer_fence2) = bridge.import_and_convert_rgba(&desc2).unwrap();
    assert!(consumer_fence2 > f2);
    let rgba2 = readback_rgba_texture(&device, &queue, tex2, 854, 480);
    let expected2 = expected_rgba_bt709(200, 128, 128);
    assert_rgba(&rgba2, 854, 480, |_, _| expected2);
    assert_eq!(bridge.stats().imports, 1);
    assert_eq!(bridge.stats().cache_hits, 1);
    assert_eq!(bridge.stats().frames_converted, 2);
}

#[test]
fn hw_video_bridge_imports_cropped_p010_hdr_zero_copy() {
    let _gpu = gpu_test_lock();
    let Some((device, queue)) = dx12_device(false, wgpu::Features::TEXTURE_FORMAT_16BIT_NORM)
    else {
        eprintln!("skip: DX12 adapter lacks TEXTURE_FORMAT_16BIT_NORM");
        return;
    };
    let Ok(surface) = D3d11VideoSurface::new(1366, 768, SurfacePixelFormat::P010) else {
        eprintln!("skip: D3D11 P010 sharing unavailable");
        return;
    };
    let Ok(mut importer) = ZeroCopyFrameImporter::new(device.clone(), queue.clone()) else {
        eprintln!("skip: ZeroCopyFrameImporter unsupported on this adapter");
        return;
    };

    let (y10, u10, v10) = (512u16, 512u16, 512u16);
    surface.fill_solid_p010(y10, u10, v10).unwrap();
    let fence_val = surface.signal_decode_done().unwrap();
    let desc = ZeroCopyFrameDescriptor::from_d3d11_surface(
        &surface,
        fence_val,
        300,
        Colorimetry::BT2020_PQ,
    )
    .unwrap();
    let (tex, consumer_fence) = importer.import_and_convert_rgba(&desc).unwrap();
    assert_eq!(tex.width(), 1366);
    assert_eq!(tex.height(), 768);
    assert!(consumer_fence > fence_val);
    let rgba = readback_rgba_texture(&device, &queue, tex, 1366, 768);
    let expected = expected_rgba_10bit_bt2020_pq(y10, u10, v10);
    assert_rgba(&rgba, 1366, 768, |_, _| expected);
    assert_eq!(importer.stats().imports, 1);
    assert_eq!(importer.stats().frames_converted, 1);
}

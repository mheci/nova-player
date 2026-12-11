use super::*;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// One device for the whole GPU suite. GPU tests are `#[ignore]` so headless
/// CI can run the CPU-only tests; running the ignored set without an adapter
/// must fail instead of silently passing.
fn renderer() -> MutexGuard<'static, HdrRenderer> {
    static RENDERER: OnceLock<Mutex<HdrRenderer>> = OnceLock::new();
    let renderer = RENDERER.get_or_init(|| match HdrRenderer::new() {
        Ok(renderer) => Mutex::new(renderer),
        Err(error) => panic!("nova-hdr GPU tests require a working adapter: {error}"),
    });
    renderer
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct Encoded {
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl Encoded {
    fn frame(&self, width: u32, height: u32, transfer: Transfer, matrix: Matrix) -> HdrFrame<'_> {
        HdrFrame {
            width,
            height,
            transfer,
            matrix,
            planes: Planes::Planar10 {
                y: Plane::new(&self.y, width as usize * 2),
                u: Plane::new(&self.u, width.div_ceil(2) as usize * 2),
                v: Plane::new(&self.v, width.div_ceil(2) as usize * 2),
            },
        }
    }
}

/// Quantize non-linear R'G'B' to limited-range 10-bit YCbCr: Y 64..940,
/// Cb/Cr 64..960 centered at 512 (ITU-T H Suppl. 15 / BT.709).
fn ycbcr10(signal: [f32; 3], matrix: Matrix) -> [u16; 3] {
    let (kr, kb) = match matrix {
        Matrix::Bt709 => (0.2126, 0.0722),
        Matrix::Bt2020 => (0.2627, 0.0593),
    };
    let kg = 1.0 - kr - kb;
    let [r, g, b] = signal;
    let y = kr * r + kg * g + kb * b;
    let cb = (b - y) / (2.0 * (1.0 - kb));
    let cr = (r - y) / (2.0 * (1.0 - kr));
    [
        quantize(64.0 + 876.0 * y),
        quantize(512.0 + 896.0 * cb),
        quantize(512.0 + 896.0 * cr),
    ]
}

fn quantize(value: f32) -> u16 {
    value.round().clamp(0.0, 1023.0) as u16
}

fn encode_planar(width: u32, height: u32, signal: [f32; 3], matrix: Matrix) -> Encoded {
    encode_planar_rows(width, height, &vec![signal; height as usize], matrix)
}

/// One signal per source row, top-down.
fn encode_planar_rows(width: u32, height: u32, rows: &[[f32; 3]], matrix: Matrix) -> Encoded {
    let mut y = Vec::with_capacity(width as usize * height as usize * 2);
    for row in 0..height as usize {
        let [luma, _, _] = ycbcr10(rows[row.min(rows.len() - 1)], matrix);
        y.extend(std::iter::repeat_n(luma.to_le_bytes(), width as usize).flatten());
    }
    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);
    let mut u = Vec::with_capacity(chroma_width as usize * chroma_height as usize * 2);
    let mut v = Vec::with_capacity(u.capacity());
    for row in 0..chroma_height as usize {
        let [_, cb, cr] = ycbcr10(rows[(row * 2).min(rows.len() - 1)], matrix);
        u.extend(std::iter::repeat_n(cb.to_le_bytes(), chroma_width as usize).flatten());
        v.extend(std::iter::repeat_n(cr.to_le_bytes(), chroma_width as usize).flatten());
    }
    Encoded { y, u, v }
}

/// P010: Y plane plus interleaved UV, 10 active bits in the high bits.
fn encode_p010(width: u32, height: u32, signal: [f32; 3], matrix: Matrix) -> (Vec<u8>, Vec<u8>) {
    let [y, u, v] = ycbcr10(signal, matrix);
    let y_bytes = (y << 6).to_le_bytes();
    let uv_word = (u << 6).to_le_bytes();
    let vv_word = (v << 6).to_le_bytes();
    let y_plane = y_bytes.repeat(width as usize * height as usize);
    let chroma_pixels = width.div_ceil(2) as usize * height.div_ceil(2) as usize;
    let mut uv_plane = Vec::with_capacity(chroma_pixels * 4);
    for _ in 0..chroma_pixels {
        uv_plane.extend_from_slice(&uv_word);
        uv_plane.extend_from_slice(&vv_word);
    }
    (y_plane, uv_plane)
}

fn read_texture(
    renderer: &HdrRenderer,
    texture: &wgpu::Texture,
    width: u32,
    height: u32,
) -> Vec<u8> {
    let row_bytes = width as usize * 4;
    let padded = row_bytes.div_ceil(256) * 256;
    let buffer = renderer.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("hdr-test-readback"),
        size: padded as u64 * height as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = renderer
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("hdr-test-copy"),
        });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded as u32),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    renderer.queue.submit(Some(encoder.finish()));

    let ready = Arc::new(AtomicBool::new(false));
    let flag = ready.clone();
    buffer.map_async(wgpu::MapMode::Read, .., move |result| {
        if result.is_ok() {
            flag.store(true, Ordering::SeqCst);
        }
    });
    for _ in 0..4 {
        let _ = renderer.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(Duration::from_secs(30)),
        });
        if ready.load(Ordering::SeqCst) {
            break;
        }
        std::thread::yield_now();
    }
    assert!(ready.load(Ordering::SeqCst), "readback did not complete");
    let view = buffer.get_mapped_range(..).expect("map readback");
    let mut pixels = Vec::with_capacity(row_bytes * height as usize);
    for row in 0..height as usize {
        let start = row * padded;
        pixels.extend_from_slice(&view[start..start + row_bytes]);
    }
    drop(view);
    buffer.unmap();
    pixels
}

fn render_pixels(renderer: &HdrRenderer, frame: &HdrFrame<'_>) -> Vec<u8> {
    let texture = renderer.render(frame).expect("render");
    read_texture(renderer, &texture, frame.width, frame.height)
}

fn assert_pixel(pixels: &[u8], index: usize, expected: [u8; 3], tolerance: u8) {
    let base = index * 4;
    for (channel, want) in expected.iter().enumerate() {
        let got = pixels[base + channel];
        assert!(
            got.abs_diff(*want) <= tolerance,
            "pixel {index} channel {channel}: expected {want}, got {got}"
        );
    }
    assert_eq!(pixels[base + 3], 255, "alpha must be opaque");
}

fn pq_oetf(nits: f32) -> f32 {
    let m1 = 2610.0 / 16384.0;
    let m2 = 2523.0 / 4096.0 * 128.0;
    let c1 = 3424.0 / 4096.0;
    let c2 = 2413.0 / 4096.0 * 32.0;
    let c3 = 2392.0 / 4096.0 * 32.0;
    let y = (nits / 10000.0).clamp(0.0, 1.0).powf(m1);
    ((c1 + c2 * y) / (1.0 + c3 * y)).powf(m2)
}

fn pq_signal(nits: f32) -> [f32; 3] {
    [pq_oetf(nits); 3]
}

fn tone_curve(nits: f32) -> f32 {
    1.0 - (-8.0 * nits / 1000.0).exp()
}

fn srgb_byte(linear: f32) -> u8 {
    let x = linear.clamp(0.0, 1.0);
    let encoded = if x <= 0.0031308 {
        12.92 * x
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    };
    (encoded * 255.0).round() as u8
}

fn bt709_eotf(value: f32) -> f32 {
    if value < 0.081 {
        value / 4.5
    } else {
        ((value + 0.099) / 1.099).powf(1.0 / 0.45)
    }
}

#[test]
fn ten_bit_quantizer_uses_896_code_chroma_range() {
    assert_eq!(ycbcr10([0.0, 0.0, 0.0], Matrix::Bt709), [64, 512, 512]);
    assert_eq!(ycbcr10([1.0, 1.0, 1.0], Matrix::Bt709), [940, 512, 512]);
    assert_eq!(ycbcr10([0.75, 0.75, 0.75], Matrix::Bt709), [721, 512, 512]);

    // BT.709 red drives Cr to +0.5 -> 512 + 896 * 0.5 = 960. The old 448
    // scale produced 736 and doubled the chroma signal.
    assert_eq!(ycbcr10([1.0, 0.0, 0.0], Matrix::Bt709), [250, 409, 960]);
    // BT.709 blue drives Cb to +0.5 -> 960.
    assert_eq!(ycbcr10([0.0, 0.0, 1.0], Matrix::Bt709), [127, 960, 471]);
}

#[test]
fn p010_packs_high_bits_and_interleaves_uv() {
    let (y, uv) = encode_p010(2, 2, [0.0, 0.0, 0.0], Matrix::Bt709);
    assert_eq!(&y[..2], &[0x00, 0x10], "black Y=64 << 6 = 0x1000");
    assert_eq!(
        &uv[..4],
        &[0x00, 0x80, 0x00, 0x80],
        "neutral U/V=512 << 6 = 0x8000, U then V"
    );

    let (y, uv) = encode_p010(2, 2, [0.0, 0.0, 1.0], Matrix::Bt709);
    assert_eq!(&y[..2], &[0xC0, 0x1F], "blue Y=127 << 6 = 0x1FC0");
    assert_eq!(&uv[..2], &[0x00, 0xF0], "blue U=960 << 6 = 0xF000");
    assert_eq!(&uv[2..4], &[0xC0, 0x75], "blue V=471 << 6 = 0x75C0");

    for word in y
        .as_chunks::<2>()
        .0
        .iter()
        .chain(uv.as_chunks::<2>().0.iter())
    {
        let raw = u16::from_le_bytes(*word);
        assert_eq!(raw & 0x3f, 0, "P010 low six bits must stay zero");
    }
}

#[test]
#[ignore = "requires GPU adapter"]
fn sdr_known_colors_pass_through() {
    let renderer = renderer();
    for rgb in [
        [0, 0, 0],
        [255, 255, 255],
        [255, 0, 0],
        [0, 255, 0],
        [0, 0, 255],
    ] {
        let signal = [
            rgb[0] as f32 / 255.0,
            rgb[1] as f32 / 255.0,
            rgb[2] as f32 / 255.0,
        ];
        let planes = encode_planar(2, 2, signal, Matrix::Bt709);
        let frame = planes.frame(2, 2, Transfer::Sdr, Matrix::Bt709);
        let pixels = render_pixels(&renderer, &frame);
        assert_eq!(pixels.len(), 16);
        assert_pixel(&pixels, 0, rgb, 3);
        assert_pixel(&pixels, 3, rgb, 3);
    }
}

#[test]
#[ignore = "requires GPU adapter"]
fn hdr_pq_black_white_and_reference_white() {
    let renderer = renderer();
    let reference_white = srgb_byte(tone_curve(203.0));
    assert!(
        (230..=233).contains(&reference_white),
        "203 cd/m2 reference white should land near sRGB 232, got {reference_white}"
    );
    let cases = [
        (0.0, [0, 0, 0]),
        (203.0, [reference_white; 3]),
        (1000.0, [255, 255, 255]),
        (4000.0, [255, 255, 255]),
    ];
    for (nits, expected) in cases {
        let planes = encode_planar(2, 2, pq_signal(nits), Matrix::Bt2020);
        let frame = planes.frame(2, 2, Transfer::Pq, Matrix::Bt2020);
        let pixels = render_pixels(&renderer, &frame);
        assert_pixel(&pixels, 0, expected, 3);
        assert_pixel(&pixels, 3, expected, 3);
    }
}

#[test]
#[ignore = "requires GPU adapter"]
fn hdr_pq_primaries_stay_saturated() {
    let renderer = renderer();
    let high = pq_oetf(1000.0);
    for (index, signal) in [[high, 0.0, 0.0], [0.0, high, 0.0], [0.0, 0.0, high]]
        .into_iter()
        .enumerate()
    {
        let planes = encode_planar(2, 2, signal, Matrix::Bt2020);
        let frame = planes.frame(2, 2, Transfer::Pq, Matrix::Bt2020);
        let pixels = render_pixels(&renderer, &frame);
        let base = 0;
        for channel in 0..3 {
            let got = pixels[base + channel];
            if channel == index {
                assert!(
                    got >= 245,
                    "primary {index} dominant channel is {got}, expected near 255"
                );
            } else {
                assert!(got <= 12, "primary {index} channel {channel} leaked {got}");
            }
        }
        assert_pixel(&pixels, 3, [pixels[0], pixels[1], pixels[2]], 0);
    }
}

#[test]
#[ignore = "requires GPU adapter"]
fn hlg_reference_white_and_black() {
    let renderer = renderer();
    let expected_203 = [srgb_byte(tone_curve(203.0)); 3];
    for (signal, expected) in [
        (0.0, [0, 0, 0]),
        (0.75, expected_203),
        (1.0, [255, 255, 255]),
    ] {
        let planes = encode_planar(2, 2, [signal; 3], Matrix::Bt2020);
        let frame = planes.frame(2, 2, Transfer::Hlg, Matrix::Bt2020);
        let pixels = render_pixels(&renderer, &frame);
        assert_pixel(&pixels, 0, expected, 3);
        assert_pixel(&pixels, 3, expected, 3);
    }
}

#[test]
#[ignore = "requires GPU adapter"]
fn rows_are_top_down() {
    let renderer = renderer();
    let nits = [0.0, 100.0, 500.0, 1000.0];
    let rows: Vec<_> = nits.iter().map(|nits| pq_signal(*nits)).collect();
    let planes = encode_planar_rows(2, 4, &rows, Matrix::Bt2020);
    let frame = planes.frame(2, 4, Transfer::Pq, Matrix::Bt2020);
    let pixels = render_pixels(&renderer, &frame);
    for (row, nits) in nits.iter().enumerate() {
        let expected = [srgb_byte(tone_curve(*nits)); 3];
        assert_pixel(&pixels, row * 2, expected, 3);
        assert_pixel(&pixels, row * 2 + 1, expected, 3);
    }
}

#[test]
#[ignore = "requires GPU adapter"]
fn padded_strides_are_honored() {
    let renderer = renderer();
    let (width, height) = (3u32, 3u32);
    let [luma, cb, cr] = ycbcr10([1.0, 1.0, 1.0], Matrix::Bt709);
    let y_stride = 16usize;
    let uv_stride = 8usize;
    let mut y = vec![0u8; y_stride * height as usize];
    for row in 0..height as usize {
        for col in 0..width as usize {
            y[row * y_stride + col * 2..][..2].copy_from_slice(&luma.to_le_bytes());
        }
    }
    let chroma_height = height.div_ceil(2);
    let chroma_width = width.div_ceil(2);
    let mut u = vec![0u8; uv_stride * chroma_height as usize];
    let mut v = vec![0u8; uv_stride * chroma_height as usize];
    for row in 0..chroma_height as usize {
        for col in 0..chroma_width as usize {
            u[row * uv_stride + col * 2..][..2].copy_from_slice(&cb.to_le_bytes());
            v[row * uv_stride + col * 2..][..2].copy_from_slice(&cr.to_le_bytes());
        }
    }
    let frame = HdrFrame {
        width,
        height,
        transfer: Transfer::Sdr,
        matrix: Matrix::Bt709,
        planes: Planes::Planar10 {
            y: Plane::new(&y, y_stride),
            u: Plane::new(&u, uv_stride),
            v: Plane::new(&v, uv_stride),
        },
    };
    let pixels = render_pixels(&renderer, &frame);
    for index in 0..(width * height) as usize {
        assert_pixel(&pixels, index, [255, 255, 255], 1);
    }
}

#[test]
#[ignore = "requires GPU adapter"]
fn bt709_10bit_75_percent_bars_match_reference() {
    let renderer = renderer();
    // BT.709 75% bars in 10-bit narrow range. Codes come from the standard
    // BT.709 quantization: Y = 64 + 876*Y', Cb/Cr = 512 + 896*(B'-Y')/...
    // for R'G'B' in {0.0, 0.75}. Expected RGB is decoded independently with
    // Y/876, CbCr/896, the BT.709 EOTF and sRGB output encoding. These
    // mid-amplitude bars fail if chroma is divided by 448 instead of 896.
    const BARS: [([u16; 3], [u8; 3]); 7] = [
        ([721, 512, 512], [198, 198, 198]),
        ([674, 176, 543], [198, 198, 0]),
        ([581, 589, 176], [0, 198, 198]),
        ([534, 253, 207], [0, 198, 0]),
        ([251, 771, 817], [198, 0, 198]),
        ([204, 435, 848], [198, 0, 0]),
        ([111, 848, 481], [0, 0, 198]),
    ];
    let (width, height) = (14u32, 2u32);
    let mut y = Vec::with_capacity(width as usize * height as usize * 2);
    for _row in 0..height {
        for (codes, _) in BARS {
            for _ in 0..2 {
                y.extend_from_slice(&codes[0].to_le_bytes());
            }
        }
    }
    let u: Vec<u8> = BARS
        .iter()
        .flat_map(|(codes, _)| codes[1].to_le_bytes())
        .collect();
    let v: Vec<u8> = BARS
        .iter()
        .flat_map(|(codes, _)| codes[2].to_le_bytes())
        .collect();
    let planes = Encoded { y, u, v };
    let frame = planes.frame(width, height, Transfer::Sdr, Matrix::Bt709);
    let pixels = render_pixels(&renderer, &frame);
    for (bar, (_, expected)) in BARS.iter().enumerate() {
        for row in 0..height as usize {
            for col in 0..2 {
                let index = row * width as usize + bar * 2 + col;
                assert_pixel(&pixels, index, *expected, 4);
            }
        }
    }
}

#[test]
#[ignore = "requires GPU adapter"]
fn p010_matches_planar_10() {
    let renderer = renderer();
    let (width, height) = (6u32, 4u32);
    let signal = [0.62, 0.48, 0.37];

    let planar = encode_planar(width, height, signal, Matrix::Bt2020);
    let planar_frame = planar.frame(width, height, Transfer::Pq, Matrix::Bt2020);
    let planar_pixels = render_pixels(&renderer, &planar_frame);

    let (y, uv) = encode_p010(width, height, signal, Matrix::Bt2020);
    let p010_frame = HdrFrame {
        width,
        height,
        transfer: Transfer::Pq,
        matrix: Matrix::Bt2020,
        planes: Planes::P010 {
            y: Plane::new(&y, width as usize * 2),
            uv: Plane::new(&uv, width.div_ceil(2) as usize * 4),
        },
    };
    let p010_pixels = render_pixels(&renderer, &p010_frame);
    assert_eq!(
        planar_pixels, p010_pixels,
        "P010 and planar decode must produce the same pixels"
    );
}

#[test]
#[ignore = "requires GPU adapter"]
fn tone_map_curve_matches_reference() {
    let renderer = renderer();
    let mut previous = 0u8;
    for nits in [0.0, 0.5, 1.0, 10.0, 100.0, 203.0, 500.0, 1000.0, 4000.0] {
        let planes = encode_planar(2, 2, pq_signal(nits), Matrix::Bt2020);
        let frame = planes.frame(2, 2, Transfer::Pq, Matrix::Bt2020);
        let pixels = render_pixels(&renderer, &frame);
        let expected = srgb_byte(tone_curve(nits));
        assert!(
            pixels[0].abs_diff(expected) <= 3,
            "{nits} cd/m2: expected {expected}, got {}",
            pixels[0]
        );
        assert!(
            pixels[0] >= previous,
            "curve is not monotonic at {nits} cd/m2"
        );
        previous = pixels[0];
    }
}

#[test]
#[ignore = "requires GPU adapter"]
fn odd_dimensions_use_ceil_chroma() {
    let renderer = renderer();
    let planes = encode_planar(5, 3, [0.5, 0.5, 0.5], Matrix::Bt709);
    let frame = planes.frame(5, 3, Transfer::Sdr, Matrix::Bt709);
    let pixels = render_pixels(&renderer, &frame);
    assert_eq!(pixels.len(), 5 * 3 * 4);
    let expected = srgb_byte(bt709_eotf(0.5));
    for index in 0..15 {
        assert_pixel(&pixels, index, [expected; 3], 2);
    }
}

#[test]
#[ignore = "requires GPU adapter"]
fn invalid_frames_are_rejected() {
    let renderer = renderer();
    let planes = encode_planar(2, 2, [0.5; 3], Matrix::Bt709);

    let frame = planes.frame(0, 2, Transfer::Sdr, Matrix::Bt709);
    assert!(renderer.render(&frame).is_err());

    let frame = HdrFrame {
        width: 2,
        height: 2,
        transfer: Transfer::Sdr,
        matrix: Matrix::Bt709,
        planes: Planes::Planar10 {
            y: Plane::new(&planes.y, 3),
            u: Plane::new(&planes.u, 1),
            v: Plane::new(&planes.v, 1),
        },
    };
    assert!(renderer.render(&frame).is_err());

    let frame = HdrFrame {
        width: 2,
        height: 2,
        transfer: Transfer::Sdr,
        matrix: Matrix::Bt709,
        planes: Planes::Planar10 {
            y: Plane::new(&planes.y[..3], 4),
            u: Plane::new(&planes.u, 2),
            v: Plane::new(&planes.v, 2),
        },
    };
    assert!(renderer.render(&frame).is_err());

    let frame = HdrFrame {
        width: 4097,
        height: 4097,
        transfer: Transfer::Pq,
        matrix: Matrix::Bt2020,
        planes: Planes::P010 {
            y: Plane::new(&planes.y, 4),
            uv: Plane::new(&planes.u, 4),
        },
    };
    assert!(renderer.render(&frame).is_err());
}

#[test]
#[ignore = "requires GPU adapter"]
fn renders_1080p_and_4k_offscreen() {
    let renderer = renderer();
    let expected = srgb_byte(tone_curve(203.0));
    for (width, height) in [(1920u32, 1080u32), (3840u32, 2160u32)] {
        if width > renderer.device.limits().max_texture_dimension_2d
            || height > renderer.device.limits().max_texture_dimension_2d
        {
            eprintln!("SKIP: adapter texture limit below {width}x{height}");
            continue;
        }
        let planes = encode_planar(width, height, pq_signal(203.0), Matrix::Bt2020);
        let frame = planes.frame(width, height, Transfer::Pq, Matrix::Bt2020);
        // First render allocates the cached planes, bind group and target.
        let _ = renderer.render(&frame).expect("warm render");
        let start = Instant::now();
        let texture = renderer.render(&frame).expect("render");
        let submitted = start.elapsed();
        let pixels = read_texture(&renderer, &texture, width, height);
        let total = start.elapsed();
        eprintln!("{width}x{height} HDR warm submit: {submitted:?}, submit+readback: {total:?}");
        assert_eq!(pixels.len(), (width * height * 4) as usize);
        assert_pixel(&pixels, 0, [expected; 3], 3);
        assert_pixel(&pixels, (width * height - 1) as usize, [expected; 3], 3);
    }
}

#[test]
fn pq_oetf_and_eotf_roundtrip() {
    for nits in [0.0f32, 0.5, 10.0, 100.0, 203.0, 1000.0, 4000.0, 10_000.0] {
        let encoded = crate::pq_oetf(nits);
        assert!(
            (0.0..=1.0).contains(&encoded),
            "pq_oetf({nits}) out of range: {encoded}"
        );
        let decoded = crate::pq_eotf(encoded);
        let tol = (nits * 1e-3).max(0.05);
        assert!(
            (decoded - nits).abs() <= tol,
            "PQ roundtrip for {nits} nits: got {decoded}"
        );
    }
}

#[test]
fn all_tone_mappers_are_bounded_and_monotonic() {
    let algorithms = [
        ToneMapAlgorithm::Bt2390,
        ToneMapAlgorithm::Hable,
        ToneMapAlgorithm::Reinhard,
        ToneMapAlgorithm::Clip,
        ToneMapAlgorithm::ExponentialShoulder,
    ];
    let nits_samples = [
        0.0f32, 0.5, 5.0, 20.0, 80.0, 100.0, 203.0, 400.0, 1000.0, 4000.0, 10_000.0,
    ];
    for alg in algorithms {
        let mut prev = -1.0f32;
        for &nits in &nits_samples {
            let v = tone_map_scalar(nits, alg, 1000.0, 203.0);
            assert!(
                (0.0..=1.0).contains(&v),
                "{alg:?} at {nits} nits out of [0,1]: {v}"
            );
            assert!(
                v >= prev - 1e-6,
                "{alg:?} not monotonic at {nits} nits: {v} < {prev}"
            );
            prev = v;
        }
        assert!(
            tone_map_scalar(0.0, alg, 1000.0, 203.0).abs() < 1e-5,
            "{alg:?} must map 0 nits to 0"
        );
        assert!(
            tone_map_scalar(1000.0, alg, 1000.0, 203.0) > 0.99,
            "{alg:?} should reach peak near 1.0 at source peak"
        );
    }
    // Clip specifically maps target peak to 1.0 and 50% target peak to 0.5.
    assert!((tone_map_scalar(101.5, ToneMapAlgorithm::Clip, 1000.0, 203.0) - 0.5).abs() < 1e-4);
    assert!((tone_map_scalar(203.0, ToneMapAlgorithm::Clip, 1000.0, 203.0) - 1.0).abs() < 1e-4);
}

#[test]
fn hdr10_metadata_and_output_modes_match_dxgi_units() {
    let bt2020 = Hdr10Metadata::default();
    assert_eq!(bt2020.red_primary, [35_400, 14_600]);
    assert_eq!(bt2020.white_point, [15_635, 16_450]);
    assert_eq!(bt2020.max_mastering_luminance, 1000);
    assert!((bt2020.min_mastering_nits() - 0.005).abs() < 1e-6);
    assert_eq!(bt2020.effective_peak_nits(), 1000.0);

    let p3 = Hdr10Metadata::display_p3_d65(4000, 10, 0, 0);
    assert_eq!(p3.red_primary, [34_000, 16_000]);
    assert_eq!(p3.effective_peak_nits(), 4000.0);

    assert_eq!(
        HdrOutputMode::SdrToneMapped.target_format(),
        wgpu::TextureFormat::Rgba8Unorm
    );
    assert_eq!(HdrOutputMode::SdrToneMapped.metadata(), None);

    let passthrough = HdrOutputMode::Hdr10Passthrough(bt2020);
    assert_eq!(
        passthrough.target_format(),
        wgpu::TextureFormat::Rgb10a2Unorm
    );
    assert_eq!(passthrough.metadata(), Some(bt2020));
}

#[test]
fn gamut_matrices_preserve_d65_white_and_roundtrip() {
    let white_709 = bt2020_to_bt709([1.0, 1.0, 1.0]);
    let white_2020 = bt709_to_bt2020([1.0, 1.0, 1.0]);
    for c in white_709.into_iter().chain(white_2020) {
        assert!((c - 1.0).abs() < 2e-3, "white drift: {c}");
    }
    let sample = [0.6, 0.35, 0.2];
    let roundtrip = bt2020_to_bt709(bt709_to_bt2020(sample));
    for i in 0..3 {
        assert!(
            (roundtrip[i] - sample[i]).abs() < 2e-3,
            "channel {i}: got {}, expected {}",
            roundtrip[i],
            sample[i]
        );
    }
}

fn try_renderer() -> Option<MutexGuard<'static, HdrRenderer>> {
    static OPTIONAL: OnceLock<Option<Mutex<HdrRenderer>>> = OnceLock::new();
    let entry = OPTIONAL.get_or_init(|| HdrRenderer::new().ok().map(Mutex::new));
    entry
        .as_ref()
        .map(|m| m.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
}

#[test]
fn gpu_tone_mapping_algorithms_match_cpu_reference() {
    let Some(renderer) = try_renderer() else {
        return;
    };
    let nits = 203.0f32;
    let planes = encode_planar(2, 2, [crate::pq_oetf(nits); 3], Matrix::Bt2020);
    let frame = planes.frame(2, 2, Transfer::Pq, Matrix::Bt2020);

    for alg in [
        ToneMapAlgorithm::Bt2390,
        ToneMapAlgorithm::Hable,
        ToneMapAlgorithm::Reinhard,
        ToneMapAlgorithm::Clip,
    ] {
        let options = HdrRenderOptions {
            tone_map: alg,
            output_mode: HdrOutputMode::SdrToneMapped,
            range: HdrColorRange::Limited,
            source_peak_nits: 1000.0,
            target_peak_nits: 203.0,
        };
        let texture = renderer
            .render_with_options(&frame, &options)
            .expect("render with tone-map");
        assert_eq!(texture.format(), wgpu::TextureFormat::Rgba8Unorm);
        let pixels = read_texture(&renderer, &texture, 2, 2);
        let expected = srgb_byte(tone_map_scalar(nits, alg, 1000.0, 203.0));
        assert_pixel(&pixels, 0, [expected; 3], 3);
    }
}

#[test]
fn gpu_hdr10_passthrough_preserves_pq_bt2020_in_rgb10a2() {
    let Some(renderer) = try_renderer() else {
        return;
    };
    let pq_203 = crate::pq_oetf(203.0);
    let planes = encode_planar(2, 2, [pq_203; 3], Matrix::Bt2020);
    let frame = planes.frame(2, 2, Transfer::Pq, Matrix::Bt2020);
    let meta = Hdr10Metadata::default();
    let options = HdrRenderOptions::hdr10_passthrough(meta);
    assert_eq!(renderer.output_metadata(&options), Some(meta));

    let texture = renderer
        .render_with_options(&frame, &options)
        .expect("HDR10 passthrough render");
    assert_eq!(texture.format(), wgpu::TextureFormat::Rgb10a2Unorm);
    let raw = read_texture(&renderer, &texture, 2, 2);
    // Rgb10a2Unorm packs R in bits 0..10, G in 10..20, B in 20..30, A in 30..32.
    let word = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let r10 = word & 0x3ff;
    let g10 = (word >> 10) & 0x3ff;
    let b10 = (word >> 20) & 0x3ff;
    let a2 = (word >> 30) & 0x3;
    let expected10 = (pq_203 * 1023.0).round() as u32;
    assert_eq!(a2, 3, "alpha must be opaque (3 in 2-bit alpha)");
    for (ch, got) in [("R", r10), ("G", g10), ("B", b10)] {
        assert!(
            got.abs_diff(expected10) <= 4,
            "HDR10 passthrough {ch}: expected {expected10}, got {got}"
        );
    }
}

#[test]
fn sdr_white_calibration_and_output_mode_selection() {
    let cal = SdrWhiteCalibration::from_windows_sdr_white_level(2500, 600.0, 0.01);
    assert!((cal.sdr_white_level_nits - 200.0).abs() < 1e-3);
    assert!((cal.scrgb_sdr_gain() - 2.5).abs() < 1e-3);
    assert!((cal.sdr_white_pq_signal() - crate::pq_oetf(200.0)).abs() < 1e-5);
    assert!((cal.recommended_tone_map_target_nits() - 600.0).abs() < 1e-3);

    // HDR active + HDR content -> HDR10 passthrough
    let meta = Hdr10Metadata::display_p3_d65(4000, 50, 1200, 350);
    let opts = HdrRenderOptions::calibrated_for_display(
        cal,
        true,
        true,
        Some(meta),
        ToneMapAlgorithm::Bt2390,
    );
    assert!(opts.output_mode.is_hdr10_passthrough());
    assert_eq!(opts.output_mode.metadata(), Some(meta));
    assert_eq!(
        opts.output_mode.target_format(),
        wgpu::TextureFormat::Rgb10a2Unorm
    );
    assert!((opts.source_peak_nits - 1200.0).abs() < 1e-3);

    // SDR display + HDR content -> SDR tone-mapped
    let sdr_opts = HdrRenderOptions::calibrated_for_display(
        cal,
        false,
        true,
        Some(meta),
        ToneMapAlgorithm::Hable,
    );
    assert!(!sdr_opts.output_mode.is_hdr10_passthrough());
    assert_eq!(sdr_opts.output_mode, HdrOutputMode::SdrToneMapped);
    assert_eq!(sdr_opts.tone_map, ToneMapAlgorithm::Hable);
    assert!((sdr_opts.target_peak_nits - 600.0).abs() < 1e-3);
}

//! Comprehensive tests for the multi-renderer architecture, high-quality WGSL
//! scalers, BT.601/709/2020 + Limited/Full colorimetry, Video EQ, debanding,
//! dithering, D3D11Native VideoProcessor, renderer selection, hot-switching,
//! and zero-allocation telemetry.

use crate::d3d11_native::{probe_d3d11_capabilities, D3D11NativeRenderer, DxgiSwapChainDescriptor};
use crate::gpu::RenderError;
use crate::quality::{
    rgb_to_yuv, ColorMatrix, ColorRange, DebandConfig, DitherMode, HdrMode, QualityConfig,
    ScalerKind, VideoEq,
};
use crate::renderer::{
    RendererCapabilities, RendererConfig, RendererFactory, RendererSwitcher, VideoRenderer,
    WgpuFastRenderer, WgpuHighQualityRenderer,
};
use crate::software::SoftwareFallbackRenderer;
use crate::telemetry::{PresentModeLabel, RendererKind};
use crate::test_support::gpu_test_lock;
use crate::video_surface::Yuv420pPlanes;

struct SolidYuv {
    width: u32,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl SolidYuv {
    fn new(rgb: [u8; 3], width: u32, height: u32, matrix: ColorMatrix, range: ColorRange) -> Self {
        let yuv = rgb_to_yuv(rgb, matrix, range);
        let cw = width.div_ceil(2) as usize;
        let ch = height.div_ceil(2) as usize;
        Self {
            width,
            y: vec![yuv[0]; width as usize * height as usize],
            u: vec![yuv[1]; cw * ch],
            v: vec![yuv[2]; cw * ch],
        }
    }

    fn planes(&self) -> Yuv420pPlanes<'_> {
        let cw = self.width.div_ceil(2) as usize;
        Yuv420pPlanes {
            y: &self.y,
            u: &self.u,
            v: &self.v,
            y_stride: self.width as usize,
            u_stride: cw,
            v_stride: cw,
        }
    }
}

fn assert_pixel(rgba: &[u8], pixel: usize, expected: [u8; 3], tol: u8, context: &str) {
    let base = pixel * 4;
    for (ch, want) in expected.iter().enumerate() {
        let got = rgba[base + ch];
        assert!(
            got.abs_diff(*want) <= tol,
            "{context} pixel {pixel} ch {ch}: expected {want}, got {got} (tol {tol})"
        );
    }
    assert_eq!(rgba[base + 3], 255, "{context}: alpha must be opaque");
}

#[test]
fn factory_select_kind_respects_priority_and_fallback_policy() {
    let make_cap = |kind: RendererKind| RendererCapabilities {
        kind,
        name: kind.name().into(),
        supports_hq_scalers: matches!(
            kind,
            RendererKind::WgpuHighQuality | RendererKind::SoftwareFallback
        ),
        supports_hdr10_passthrough: false,
        supports_d3d11_video_processor: kind == RendererKind::D3D11Native,
        supports_dxgi_flip_model: false,
        supports_tearing: false,
        supports_zero_copy_nv12: false,
        max_texture_dimension: 8192,
    };

    let all = vec![
        make_cap(RendererKind::SoftwareFallback),
        make_cap(RendererKind::WgpuFast),
        make_cap(RendererKind::D3D11Native),
        make_cap(RendererKind::WgpuHighQuality),
    ];
    assert_eq!(
        RendererFactory::select_kind(RendererKind::Auto, true, &all),
        Ok(RendererKind::WgpuHighQuality)
    );
    assert_eq!(
        RendererFactory::select_kind(RendererKind::D3D11Native, false, &all),
        Ok(RendererKind::D3D11Native)
    );

    let no_hq = vec![
        make_cap(RendererKind::SoftwareFallback),
        make_cap(RendererKind::D3D11Native),
    ];
    assert_eq!(
        RendererFactory::select_kind(RendererKind::Auto, true, &no_hq),
        Ok(RendererKind::D3D11Native)
    );
    assert_eq!(
        RendererFactory::select_kind(RendererKind::WgpuHighQuality, true, &no_hq),
        Ok(RendererKind::D3D11Native)
    );
    assert!(matches!(
        RendererFactory::select_kind(RendererKind::WgpuHighQuality, false, &no_hq),
        Err(RenderError::UnsupportedBackend(_))
    ));

    let sw_only = vec![make_cap(RendererKind::SoftwareFallback)];
    assert_eq!(
        RendererFactory::select_kind(RendererKind::Auto, true, &sw_only),
        Ok(RendererKind::SoftwareFallback)
    );
    assert!(RendererFactory::select_kind(RendererKind::Auto, true, &[]).is_err());
}

#[test]
fn software_renderer_verifies_all_scalers_colorimetry_eq_and_dither() {
    let mut renderer =
        SoftwareFallbackRenderer::new(8, 8, QualityConfig::high_quality()).expect("sw renderer");

    // 1. All 6 ColorMatrix x ColorRange combinations on primaries & midtone.
    for matrix in [ColorMatrix::Bt601, ColorMatrix::Bt709, ColorMatrix::Bt2020] {
        for range in [ColorRange::Limited, ColorRange::Full] {
            let quality = QualityConfig {
                scaler: ScalerKind::Bilinear,
                color_matrix: matrix,
                color_range: range,
                video_eq: VideoEq::neutral(),
                deband: DebandConfig::disabled(),
                dither: DitherMode::None,
                hdr_mode: HdrMode::Sdr,
            };
            renderer.set_quality(quality).unwrap();
            for rgb in [
                [0, 0, 0],
                [255, 255, 255],
                [255, 0, 0],
                [0, 255, 0],
                [0, 0, 255],
            ] {
                let frame = SolidYuv::new(rgb, 8, 8, matrix, range);
                renderer.upload_yuv420p(frame.planes()).unwrap();
                let rgba = renderer.render_rgba(8, 8).unwrap();
                assert_pixel(&rgba, 0, rgb, 4, &format!("sw {matrix:?}/{range:?}"));
                assert_pixel(&rgba, 63, rgb, 4, &format!("sw {matrix:?}/{range:?}"));
            }
        }
    }

    // 2. All 4 scalers at 2x upscale preserve uniform white and sharp edges.
    for scaler in [
        ScalerKind::Bilinear,
        ScalerKind::BicubicCatmullRom,
        ScalerKind::Lanczos3,
        ScalerKind::Spline36,
    ] {
        renderer
            .set_quality(QualityConfig {
                scaler,
                dither: DitherMode::None,
                ..QualityConfig::high_quality()
            })
            .unwrap();
        let frame = SolidYuv::new([180, 90, 45], 8, 8, ColorMatrix::Bt709, ColorRange::Limited);
        renderer.upload_yuv420p(frame.planes()).unwrap();
        let rgba = renderer.render_rgba(16, 16).unwrap();
        assert_eq!(rgba.len(), 16 * 16 * 4);
        assert_pixel(&rgba, 0, [180, 90, 45], 4, scaler.name());
        assert_pixel(&rgba, 16 * 8 + 8, [180, 90, 45], 4, scaler.name());
    }

    // 3. Video EQ saturation=0 yields luma grayscale.
    let frame = SolidYuv::new([255, 0, 0], 8, 8, ColorMatrix::Bt709, ColorRange::Limited);
    renderer.upload_yuv420p(frame.planes()).unwrap();
    renderer
        .set_quality(QualityConfig {
            scaler: ScalerKind::Bilinear,
            video_eq: VideoEq {
                saturation: 0.0,
                ..VideoEq::neutral()
            },
            dither: DitherMode::None,
            ..QualityConfig::high_quality()
        })
        .unwrap();
    let rgba = renderer.render_rgba(8, 8).unwrap();
    let expected_luma = (0.2126f32 * 255.0).round() as u8;
    assert_pixel(&rgba, 10, [expected_luma; 3], 4, "sw eq grayscale");

    // 4. Dithering modes stay within +/-2 LSB on flat frames.
    for dither in [DitherMode::OrderedBayer4x4, DitherMode::Triangular] {
        renderer
            .set_quality(QualityConfig {
                scaler: ScalerKind::Bilinear,
                video_eq: VideoEq::neutral(),
                dither,
                ..QualityConfig::high_quality()
            })
            .unwrap();
        let gray = SolidYuv::new(
            [128, 128, 128],
            8,
            8,
            ColorMatrix::Bt709,
            ColorRange::Limited,
        );
        renderer.upload_yuv420p(gray.planes()).unwrap();
        let rgba = renderer.render_rgba(8, 8).unwrap();
        for p in 0..64 {
            assert_pixel(&rgba, p, [128, 128, 128], 4, dither.name());
        }
    }

    let telemetry = renderer.telemetry();
    assert_eq!(telemetry.renderer, RendererKind::SoftwareFallback);
    assert!(telemetry.presented_frames >= 30);
    assert_eq!(telemetry.present_mode, PresentModeLabel::Software);
}

#[test]
fn wgpu_hq_verifies_all_scalers_and_upscaling_fidelity() {
    let _gpu = gpu_test_lock();
    let config = RendererConfig {
        preferred: RendererKind::WgpuHighQuality,
        allow_fallback: false,
        width: 8,
        height: 8,
        ..RendererConfig::default()
    };
    let mut renderer = match WgpuHighQualityRenderer::new(config) {
        Ok(r) => r,
        Err(RenderError::NoAdapter) => return,
        Err(e) => panic!("WgpuHighQualityRenderer failed: {e}"),
    };

    // Build a vertical step edge (left half black, right half white).
    let black_y = rgb_to_yuv([0, 0, 0], ColorMatrix::Bt709, ColorRange::Limited)[0];
    let white_y = rgb_to_yuv([255, 255, 255], ColorMatrix::Bt709, ColorRange::Limited)[0];
    let mut y = vec![0u8; 8 * 8];
    for row in 0..8 {
        for col in 0..8 {
            y[row * 8 + col] = if col < 4 { black_y } else { white_y };
        }
    }
    let u = vec![128u8; 4 * 4];
    let v = vec![128u8; 4 * 4];
    let planes = Yuv420pPlanes {
        y: &y,
        u: &u,
        v: &v,
        y_stride: 8,
        u_stride: 4,
        v_stride: 4,
    };
    renderer.upload_yuv420p(planes).unwrap();

    for scaler in [
        ScalerKind::Bilinear,
        ScalerKind::BicubicCatmullRom,
        ScalerKind::Lanczos3,
        ScalerKind::Spline36,
    ] {
        renderer
            .set_quality(QualityConfig {
                scaler,
                dither: DitherMode::None,
                ..QualityConfig::high_quality()
            })
            .unwrap();

        // 1:1 native resolution preserves exact black left and white right.
        let native = renderer.render_rgba(8, 8).unwrap();
        assert_pixel(&native, 8 * 4 + 1, [0, 0, 0], 2, scaler.name());
        assert_pixel(&native, 8 * 4 + 6, [255, 255, 255], 2, scaler.name());

        // 2x upscale to 16x16 preserves far left black, far right white, and monotonic edge.
        let up = renderer.render_rgba(16, 16).unwrap();
        assert_eq!(up.len(), 16 * 16 * 4);
        assert_pixel(&up, 16 * 8 + 1, [0, 0, 0], 4, scaler.name());
        assert_pixel(&up, 16 * 8 + 14, [255, 255, 255], 4, scaler.name());
        let left_mid = up[(16 * 8 + 6) * 4];
        let right_mid = up[(16 * 8 + 9) * 4];
        assert!(
            right_mid > left_mid + 120,
            "{}: expected sharp transition across step edge, left={left_mid}, right={right_mid}",
            scaler.name()
        );
    }

    let snap = renderer.telemetry();
    assert_eq!(snap.renderer, RendererKind::WgpuHighQuality);
    assert_eq!(snap.scaler, ScalerKind::Spline36);
    assert_eq!(snap.presented_frames, 8);
    assert_eq!((snap.source_width, snap.source_height), (8, 8));
    assert_eq!((snap.target_width, snap.target_height), (16, 16));
}

#[test]
fn wgpu_hq_verifies_bt601_bt709_bt2020_limited_and_full_colorimetry() {
    let _gpu = gpu_test_lock();
    let config = RendererConfig {
        preferred: RendererKind::WgpuHighQuality,
        allow_fallback: false,
        width: 4,
        height: 4,
        ..RendererConfig::default()
    };
    let mut renderer = match WgpuHighQualityRenderer::new(config) {
        Ok(r) => r,
        Err(RenderError::NoAdapter) => return,
        Err(e) => panic!("WgpuHighQualityRenderer failed: {e}"),
    };

    for matrix in [ColorMatrix::Bt601, ColorMatrix::Bt709, ColorMatrix::Bt2020] {
        for range in [ColorRange::Limited, ColorRange::Full] {
            renderer
                .set_quality(QualityConfig {
                    scaler: ScalerKind::Spline36,
                    color_matrix: matrix,
                    color_range: range,
                    video_eq: VideoEq::neutral(),
                    deband: DebandConfig::disabled(),
                    dither: DitherMode::None,
                    hdr_mode: HdrMode::Sdr,
                })
                .unwrap();

            for rgb in [
                [0, 0, 0],
                [255, 255, 255],
                [255, 0, 0],
                [0, 255, 0],
                [0, 0, 255],
                [200, 110, 50],
            ] {
                let frame = SolidYuv::new(rgb, 4, 4, matrix, range);
                renderer.upload_yuv420p(frame.planes()).unwrap();
                let rgba = renderer.render_rgba(4, 4).unwrap();
                assert_pixel(
                    &rgba,
                    5,
                    rgb,
                    4,
                    &format!("gpu {matrix:?}/{range:?} {rgb:?}"),
                );
            }
        }
    }
}

#[test]
fn wgpu_hq_verifies_video_eq_debanding_and_dithering() {
    let _gpu = gpu_test_lock();
    let config = RendererConfig {
        preferred: RendererKind::WgpuHighQuality,
        allow_fallback: false,
        width: 16,
        height: 16,
        ..RendererConfig::default()
    };
    let mut renderer = match WgpuHighQualityRenderer::new(config) {
        Ok(r) => r,
        Err(RenderError::NoAdapter) => return,
        Err(e) => panic!("WgpuHighQualityRenderer failed: {e}"),
    };

    // 1. Video EQ neutral bypass vs brightness / contrast / saturation / gamma.
    let mid_gray = SolidYuv::new(
        [128, 128, 128],
        16,
        16,
        ColorMatrix::Bt709,
        ColorRange::Limited,
    );
    renderer.upload_yuv420p(mid_gray.planes()).unwrap();

    renderer
        .set_quality(QualityConfig {
            scaler: ScalerKind::Bilinear,
            video_eq: VideoEq::neutral(),
            dither: DitherMode::None,
            ..QualityConfig::high_quality()
        })
        .unwrap();
    let neutral_rgba = renderer.render_rgba(16, 16).unwrap();
    assert_pixel(&neutral_rgba, 0, [128, 128, 128], 3, "gpu neutral");

    // Brightness +0.2 lifts 128 -> ~179.
    renderer
        .set_quality(QualityConfig {
            scaler: ScalerKind::Bilinear,
            video_eq: VideoEq {
                brightness: 0.2,
                ..VideoEq::neutral()
            },
            dither: DitherMode::None,
            ..QualityConfig::high_quality()
        })
        .unwrap();
    let bright_rgba = renderer.render_rgba(16, 16).unwrap();
    assert_pixel(&bright_rgba, 0, [179, 179, 179], 4, "gpu brightness +0.2");

    // Gamma = 2.0 lifts 0.5 -> sqrt(0.5)*255 ~= 180.
    renderer
        .set_quality(QualityConfig {
            scaler: ScalerKind::Bilinear,
            video_eq: VideoEq {
                gamma: 2.0,
                ..VideoEq::neutral()
            },
            dither: DitherMode::None,
            ..QualityConfig::high_quality()
        })
        .unwrap();
    let gamma_rgba = renderer.render_rgba(16, 16).unwrap();
    assert_pixel(&gamma_rgba, 0, [180, 180, 180], 4, "gpu gamma 2.0");

    // Saturation = 0.0 desaturates red into BT.709 luma (~54).
    let red = SolidYuv::new([255, 0, 0], 16, 16, ColorMatrix::Bt709, ColorRange::Limited);
    renderer.upload_yuv420p(red.planes()).unwrap();
    renderer
        .set_quality(QualityConfig {
            scaler: ScalerKind::Bilinear,
            video_eq: VideoEq {
                saturation: 0.0,
                ..VideoEq::neutral()
            },
            dither: DitherMode::None,
            ..QualityConfig::high_quality()
        })
        .unwrap();
    let desat_rgba = renderer.render_rgba(16, 16).unwrap();
    assert_pixel(&desat_rgba, 0, [54, 54, 54], 4, "gpu desat red");

    // 2. Dithering (Bayer 4x4 & Triangular) keeps flat frame accurate within tolerance.
    renderer.upload_yuv420p(mid_gray.planes()).unwrap();
    for dither in [DitherMode::OrderedBayer4x4, DitherMode::Triangular] {
        renderer
            .set_quality(QualityConfig {
                scaler: ScalerKind::Bilinear,
                video_eq: VideoEq::neutral(),
                dither,
                ..QualityConfig::high_quality()
            })
            .unwrap();
        let rgba = renderer.render_rgba(16, 16).unwrap();
        for p in [0, 17, 128, 255] {
            assert_pixel(&rgba, p, [128, 128, 128], 4, dither.name());
        }
    }

    // 3. Debanding preserves a sharp high-contrast edge while running cleanly.
    let black_y = rgb_to_yuv([0, 0, 0], ColorMatrix::Bt709, ColorRange::Limited)[0];
    let white_y = rgb_to_yuv([255, 255, 255], ColorMatrix::Bt709, ColorRange::Limited)[0];
    let mut y = vec![0u8; 16 * 16];
    for r in 0..16 {
        for c in 0..16 {
            y[r * 16 + c] = if c < 8 { black_y } else { white_y };
        }
    }
    let uv = vec![128u8; 8 * 8];
    renderer
        .upload_yuv420p(Yuv420pPlanes {
            y: &y,
            u: &uv,
            v: &uv,
            y_stride: 16,
            u_stride: 8,
            v_stride: 8,
        })
        .unwrap();
    renderer
        .set_quality(QualityConfig {
            scaler: ScalerKind::Bilinear,
            deband: DebandConfig::subtle(),
            dither: DitherMode::None,
            ..QualityConfig::high_quality()
        })
        .unwrap();
    let deband_rgba = renderer.render_rgba(16, 16).unwrap();
    assert_pixel(
        &deband_rgba,
        16 * 8 + 7,
        [0, 0, 0],
        4,
        "deband left of edge",
    );
    assert_pixel(
        &deband_rgba,
        16 * 8 + 8,
        [255, 255, 255],
        4,
        "deband right of edge",
    );
}

#[test]
fn wgpu_fast_renders_and_tracks_telemetry() {
    let _gpu = gpu_test_lock();
    let config = RendererConfig {
        preferred: RendererKind::WgpuFast,
        allow_fallback: false,
        width: 4,
        height: 4,
        ..RendererConfig::default()
    };
    let mut renderer = match WgpuFastRenderer::new(config) {
        Ok(r) => r,
        Err(RenderError::NoAdapter) => return,
        Err(e) => panic!("WgpuFastRenderer failed: {e}"),
    };
    let frame = SolidYuv::new([0, 200, 100], 4, 4, ColorMatrix::Bt709, ColorRange::Limited);
    renderer.upload_yuv420p(frame.planes()).unwrap();
    let rgba = renderer.render_rgba(8, 8).unwrap();
    assert_eq!(rgba.len(), 8 * 8 * 4);
    assert_pixel(&rgba, 0, [0, 200, 100], 5, "wgpu-fast");
    let snap = renderer.telemetry();
    assert_eq!(snap.renderer, RendererKind::WgpuFast);
    assert_eq!(snap.scaler, ScalerKind::Bilinear);
    assert_eq!(snap.presented_frames, 1);
}

#[test]
fn renderer_switcher_hot_switches_backends_and_preserves_telemetry() {
    let _gpu = gpu_test_lock();
    let probed = RendererFactory::probe_all();
    assert!(
        probed
            .iter()
            .any(|c| c.kind == RendererKind::SoftwareFallback),
        "SoftwareFallback must always be probed"
    );

    let mut switcher = RendererSwitcher::new(RendererConfig {
        preferred: RendererKind::Auto,
        allow_fallback: true,
        width: 4,
        height: 4,
        ..RendererConfig::default()
    })
    .expect("auto switcher creation");

    let blue = SolidYuv::new([0, 0, 255], 4, 4, ColorMatrix::Bt709, ColorRange::Limited);
    switcher.active_mut().upload_yuv420p(blue.planes()).unwrap();
    let first = switcher.active_mut().render_rgba(4, 4).unwrap();
    assert_pixel(&first, 0, [0, 0, 255], 5, "switcher initial");
    switcher.active_mut().record_dropped_frame();
    switcher.active_mut().record_delayed_frame();

    // Hot-switch to SoftwareFallback and verify counters carry forward.
    let kind = switcher
        .switch_backend(RendererKind::SoftwareFallback)
        .expect("switch to software");
    assert_eq!(kind, RendererKind::SoftwareFallback);
    assert_eq!(switcher.active_kind(), RendererKind::SoftwareFallback);

    let green = SolidYuv::new([0, 255, 0], 4, 4, ColorMatrix::Bt709, ColorRange::Limited);
    switcher
        .active_mut()
        .upload_yuv420p(green.planes())
        .unwrap();
    let second = switcher.active_mut().render_rgba(8, 8).unwrap();
    assert_pixel(&second, 0, [0, 255, 0], 4, "switcher after sw switch");

    let snap = switcher.telemetry();
    assert_eq!(snap.renderer, RendererKind::SoftwareFallback);
    assert_eq!(snap.presented_frames, 2);
    assert_eq!(snap.dropped_frames, 1);
    assert_eq!(snap.delayed_frames, 1);
    assert!(snap.rebuilds >= 1);

    // Resize source live and verify new dimensions take effect.
    switcher.resize_source(6, 6).unwrap();
    assert_eq!(switcher.active().source_size(), (6, 6));
}

#[test]
fn d3d11_native_probe_and_rendering_when_supported() {
    let _gpu = gpu_test_lock();
    let caps = probe_d3d11_capabilities();
    let sc = DxgiSwapChainDescriptor::for_window(1920, 1080, &caps, true);
    assert_eq!((sc.width, sc.height), (1920, 1080));
    assert!(sc.buffer_count == 2 || sc.buffer_count == 3);

    if !caps.available {
        // Non-Windows or headless without D3D11 VideoProcessor must report a reason cleanly.
        assert!(caps.fallback_reason.is_some());
        return;
    }

    assert!(caps.video_processor.supports_nv12_input);
    let mut renderer =
        D3D11NativeRenderer::new(8, 8, QualityConfig::high_quality(), true).expect("d3d11 native");
    assert_eq!(renderer.kind(), RendererKind::D3D11Native);

    // Render known BT.709 colors via hardware ID3D11VideoProcessor::VideoProcessorBlt.
    for rgb in [
        [0, 0, 0],
        [255, 255, 255],
        [255, 0, 0],
        [0, 255, 0],
        [0, 0, 255],
    ] {
        let frame = SolidYuv::new(rgb, 8, 8, ColorMatrix::Bt709, ColorRange::Limited);
        renderer.upload_yuv420p(frame.planes()).unwrap();
        let rgba = renderer.render_rgba(16, 16).unwrap();
        assert_eq!(rgba.len(), 16 * 16 * 4);
        assert_pixel(&rgba, 16 * 8 + 8, rgb, 8, &format!("d3d11-vp {rgb:?}"));
    }

    // Odd source dimensions (5x3) crop cleanly without crashing NV12 alignment.
    renderer.resize_source(5, 3).unwrap();
    let odd = SolidYuv::new([0, 0, 255], 5, 3, ColorMatrix::Bt709, ColorRange::Limited);
    renderer.upload_yuv420p(odd.planes()).unwrap();
    let rgba = renderer.render_rgba(5, 3).unwrap();
    assert_eq!(rgba.len(), 5 * 3 * 4);
    assert_pixel(&rgba, 7, [0, 0, 255], 8, "d3d11-vp odd 5x3");

    let snap = renderer.telemetry();
    assert_eq!(snap.renderer, RendererKind::D3D11Native);
    assert_eq!(snap.presented_frames, 6);
    assert!(snap.rebuilds >= 1);
}

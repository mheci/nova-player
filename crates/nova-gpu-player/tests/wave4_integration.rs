//! Wave 4 production integration tests for `nova-gpu-player`:
//! CLI flags, GPU alpha-blended subtitle overlay, CAS/deinterlace/custom WGSL
//! shader chain + PNG screenshot capture, auto-profiles, keymap presets,
//! MPV JSON-RPC IPC dispatch, and D3D11VA zero-copy HW pipeline fallback.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use nova_engine::{IpcCommand, IpcValue, KeyChord, KeymapPreset};
use nova_gpu_player::{
    apply_profile_overrides, capture_hq_screenshot_png, dispatch_ipc_command,
    evaluate_auto_profiles, format_hw_probe_report_with_display, is_hls_url, is_remote_url,
    parse_args_from, redacted_display_name, CliOutcome, ControlAction, ControlState, Hotkey,
    HwDecodeMode, HwDecodePipeline, HwProbeSummary, SubtitleController, SubtitleOverlayPass,
};
use nova_media::{
    ChromaSubsampling, ColorMetadata, ColorPrimaries, MatrixCoefficients, MediaInfo,
    TransferCharacteristics, VideoStreamInfo,
};
use nova_playback::VideoFrame;
use nova_render::{
    probe_primary_display, CasConfig, DeinterlaceMode, HqVideoSurface, PresentModePolicy,
    QualityConfig, RendererKind, ScalerKind, ShaderChain, Yuv420pPlanes,
};
use nova_subtitle::SubtitleDocument;

fn gpu_test_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

fn require_device() -> (wgpu::Device, wgpu::Queue) {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))
    .expect("GPU adapter required for nova-gpu-player integration test");
    pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("nova-gpu-player-wave4-test"),
        required_features: wgpu::Features::empty(),
        required_limits: wgpu::Limits::default(),
        ..Default::default()
    }))
    .expect("wgpu device")
}

#[test]
fn cli_parses_all_wave4_flags_and_rejects_invalid_values() {
    let args = parse_args_from([
        "https://cdn.example.com/live/master.m3u8?token=secret123",
        "--cas",
        "0.65",
        "--deinterlace",
        "bob-top",
        "--shader",
        "hooks/grain.wgsl",
        "--shader",
        "hooks/vibrance.wgsl",
        "--present-mode",
        "vrr",
        "--display-sync",
        "--hwdecode",
        "auto",
        "--sub",
        "subs/en.ass",
        "--sub",
        "subs/ja.srt",
        "--sub-delay",
        "-250",
        "--auto-profiles",
        "--keymap",
        "mpv",
    ])
    .unwrap();

    assert!(is_remote_url(args.path.as_deref().unwrap()));
    assert!(is_hls_url(args.path.as_deref().unwrap()));
    let safe = redacted_display_name(args.path.as_deref().unwrap());
    assert!(!safe.contains("secret123"));

    assert!((args.cas_sharpness - 0.65).abs() < 1e-6);
    assert_eq!(args.deinterlace, DeinterlaceMode::BobTopField);
    assert_eq!(
        args.custom_shaders,
        vec!["hooks/grain.wgsl", "hooks/vibrance.wgsl"]
    );
    assert_eq!(args.present_mode, PresentModePolicy::VrrTearing);
    assert!(args.display_sync);
    assert_eq!(args.hwdecode, HwDecodeMode::Auto);
    assert_eq!(args.subtitle_paths, vec!["subs/en.ass", "subs/ja.srt"]);
    assert_eq!(args.subtitle_delay_ms, -250);
    assert!(args.auto_profiles);
    assert_eq!(args.keymap, KeymapPreset::Mpv);

    // Invalid bounds & values rejected cleanly.
    assert!(matches!(
        parse_args_from(["clip.mp4", "--cas", "1.5"]),
        Err(CliOutcome::Error(_))
    ));
    assert!(matches!(
        parse_args_from(["clip.mp4", "--deinterlace", "yadif"]),
        Err(CliOutcome::Error(_))
    ));
    assert!(matches!(
        parse_args_from(["clip.mp4", "--present-mode", "adaptive"]),
        Err(CliOutcome::Error(_))
    ));
    assert!(matches!(
        parse_args_from(["clip.mp4", "--hwdecode", "nvdec"]),
        Err(CliOutcome::Error(_))
    ));
    assert!(matches!(
        parse_args_from(["clip.mp4", "--keymap", "emacs"]),
        Err(CliOutcome::Error(_))
    ));
}

#[test]
fn hotkeys_and_keymap_presets_dispatch_cas_deinterlace_subs_and_screenshots() {
    let mut state = ControlState::default();

    // C cycles CAS sharpening; I cycles deinterlace; V/J/Z/X control subtitles; F5/Shift+F5 screenshot.
    assert_eq!(
        state.handle_hotkey(
            Hotkey::Char {
                ch: 'c',
                shift: false
            },
            0.0,
            false
        ),
        ControlAction::UpdateCas(0.35)
    );
    assert_eq!(
        state.handle_hotkey(
            Hotkey::Char {
                ch: 'i',
                shift: false
            },
            0.0,
            false
        ),
        ControlAction::UpdateDeinterlace(DeinterlaceMode::BobTopField)
    );
    assert_eq!(
        state.handle_hotkey(
            Hotkey::Char {
                ch: 'v',
                shift: false
            },
            0.0,
            false
        ),
        ControlAction::ToggleSubtitles(false)
    );
    assert_eq!(
        state.handle_hotkey(
            Hotkey::Char {
                ch: 'j',
                shift: false
            },
            0.0,
            false
        ),
        ControlAction::CycleSubtitleTrack
    );
    assert_eq!(
        state.handle_hotkey(
            Hotkey::Char {
                ch: 'z',
                shift: false
            },
            0.0,
            false
        ),
        ControlAction::SetSubtitleDelay(-100)
    );
    assert_eq!(
        state.handle_hotkey(
            Hotkey::Char {
                ch: 'x',
                shift: false
            },
            0.0,
            false
        ),
        ControlAction::SetSubtitleDelay(0)
    );
    assert_eq!(
        state.handle_hotkey(Hotkey::F5 { shift: false }, 0.0, false),
        ControlAction::ScreenshotRendered
    );
    assert_eq!(
        state.handle_hotkey(Hotkey::F5 { shift: true }, 0.0, false),
        ControlAction::ScreenshotSource
    );

    // Switch to MPV keymap preset and dispatch via KeyChord.
    state.set_keymap_preset(KeymapPreset::Mpv);
    let chord = KeyChord::parse("Space").unwrap();
    assert_eq!(
        state.handle_key_chord(&chord, 5.0, false),
        ControlAction::TogglePause
    );
    let hud_chord = KeyChord::parse("Shift+I").unwrap();
    assert_eq!(
        state.handle_key_chord(&hud_chord, 5.0, false),
        ControlAction::ToggleHud(true)
    );
}

#[test]
fn gpu_subtitle_overlay_blends_atlas_over_video_and_caches_generation() {
    let _gpu = gpu_test_lock();
    let (device, queue) = require_device();

    let (w, h) = (320u32, 180u32);
    let srt = "1\n00:00:00,000 --> 00:00:05,000\nNOVA GPU SUBTITLE TEST\n";
    let mut subs = SubtitleController::new();
    subs.push_document("test.srt", SubtitleDocument::from_str_auto(srt).unwrap());
    let atlas = subs
        .compose_at(1.0, w, h)
        .expect("subtitle atlas frame")
        .clone();
    assert!(!atlas.is_empty());

    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("sub-overlay-test-target"),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = target.create_view(&wgpu::TextureViewDescriptor::default());

    let mut overlay = SubtitleOverlayPass::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("sub-overlay-test"),
    });
    // Clear background to black first, then alpha-blend subtitle overlay.
    {
        let _clear = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("clear-black"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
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
    }
    overlay.draw(&device, &queue, &mut encoder, &view, &atlas);
    assert_eq!(overlay.uploaded_generation(), Some(atlas.generation));

    let row_bytes = w * 4;
    let padded = row_bytes.div_ceil(256) * 256;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("sub-overlay-readback"),
        size: u64::from(padded) * u64::from(h),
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
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded),
                rows_per_image: Some(h),
            },
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(Some(encoder.finish()));

    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    readback.map_async(wgpu::MapMode::Read, .., move |res| {
        if res.is_ok() {
            flag.store(true, Ordering::SeqCst);
        }
    });
    let _ = device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(Duration::from_secs(10)),
    });
    assert!(done.load(Ordering::SeqCst));
    let mapped = readback.get_mapped_range(..).expect("mapped");
    let mut lit_pixels = 0usize;
    for row in 0..h as usize {
        let slice = &mapped[row * padded as usize..row * padded as usize + row_bytes as usize];
        for px in slice.as_chunks::<4>().0 {
            if px[0] > 100 || px[1] > 100 || px[2] > 100 {
                lit_pixels += 1;
            }
        }
    }
    drop(mapped);
    readback.unmap();
    assert!(
        lit_pixels > 50,
        "expected visible GPU-composited subtitle pixels over black frame, got {lit_pixels}"
    );
}

#[test]
fn shader_chain_custom_wgsl_and_png_screenshot_capture_work_end_to_end() {
    let _gpu = gpu_test_lock();
    let (device, queue) = require_device();

    let (w, h) = (32u32, 32u32);
    let y = vec![140u8; (w * h) as usize];
    let u = vec![128u8; ((w / 2) * (h / 2)) as usize];
    let v = vec![128u8; ((w / 2) * (h / 2)) as usize];
    let frame = VideoFrame::new(
        w as usize,
        h as usize,
        w as usize,
        0.5,
        y.clone(),
        u.clone(),
        v.clone(),
    )
    .unwrap();

    // Custom WGSL hook + CAS + Deinterlace execute cleanly via ShaderChain.
    let mut surface = HqVideoSurface::new(
        &device,
        &queue,
        w,
        h,
        wgpu::TextureFormat::Rgba8Unorm,
        QualityConfig::high_quality(),
    )
    .unwrap();
    surface
        .upload(Yuv420pPlanes {
            y: &y,
            u: &u,
            v: &v,
            y_stride: w as usize,
            u_stride: (w / 2) as usize,
            v_stride: (w / 2) as usize,
        })
        .unwrap();
    let mut chain = ShaderChain::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    chain.set_deinterlace(DeinterlaceMode::BobTopField);
    chain.set_cas(CasConfig::new(0.5));
    chain
        .add_custom_wgsl(
            "passthrough-hook",
            r#"
@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_sampler: sampler;
@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    return textureSample(src_tex, src_sampler, in.uv);
}
"#,
        )
        .unwrap();
    let out = chain.render_hq_surface_rgba(&surface, w, h).unwrap();
    assert_eq!(out.len(), (w * h * 4) as usize);

    // PNG screenshot capture (rendered with CAS + deinterlace, and source without post-FX).
    let ren_path = std::env::temp_dir().join("nova_wave4_rendered_shot.png");
    let src_path = std::env::temp_dir().join("nova_wave4_source_shot.png");
    let (rw, rh) = capture_hq_screenshot_png(
        &device,
        &queue,
        &frame,
        QualityConfig::high_quality(),
        0.5,
        DeinterlaceMode::BobTopField,
        true,
        (64, 64),
        &ren_path,
    )
    .unwrap();
    assert_eq!((rw, rh), (64, 64));
    let (sw, sh) = capture_hq_screenshot_png(
        &device,
        &queue,
        &frame,
        QualityConfig::high_quality(),
        0.5,
        DeinterlaceMode::BobTopField,
        false,
        (64, 64),
        &src_path,
    )
    .unwrap();
    assert_eq!((sw, sh), (32, 32));
    assert_eq!(
        &std::fs::read(&ren_path).unwrap()[..8],
        &[137, 80, 78, 71, 13, 10, 26, 10]
    );
    assert_eq!(
        &std::fs::read(&src_path).unwrap()[..8],
        &[137, 80, 78, 71, 13, 10, 26, 10]
    );
    let _ = std::fs::remove_file(&ren_path);
    let _ = std::fs::remove_file(&src_path);
}

#[test]
fn auto_profile_ipc_hw_probe_and_hw_pipeline_fallback_integrate_cleanly() {
    let _gpu = gpu_test_lock();
    let (device, queue) = require_device();

    // Display timing probe + HW probe report includes DXGI display line.
    let display = probe_primary_display();
    let hw = HwProbeSummary::probe();
    let report = format_hw_probe_report_with_display(&hw, &[], &display);
    assert!(report.contains("Display (DXGI):"));
    assert!(report.contains("SDR-white="));

    // HwDecodePipeline::open_for_stream handles Off and unsupported codecs gracefully.
    let off_pipe = HwDecodePipeline::open_for_stream(
        HwDecodeMode::Off,
        Some("h264"),
        1920,
        1080,
        None,
        &device,
        &queue,
    );
    assert!(!off_pipe.is_hw_active());
    assert!(off_pipe.hud_label().starts_with("SW: Rust"));

    let vp9_pipe = HwDecodePipeline::open_for_stream(
        HwDecodeMode::Auto,
        Some("vp9"),
        1920,
        1080,
        None,
        &device,
        &queue,
    );
    assert!(!vp9_pipe.is_hw_active());
    assert!(vp9_pipe.fallback_reason().is_some());

    // AutoProfile + IPC integration.
    let info = MediaInfo {
        container_format: "mkv".into(),
        file_size: Some(50_000_000),
        duration_seconds: Some(120.0),
        overall_bitrate_bps: Some(5_000_000),
        chapters: Vec::new(),
        video_streams: vec![VideoStreamInfo {
            track_id: 1,
            codec: "hevc".into(),
            width: Some(3840),
            height: Some(2160),
            fps: Some(23.976),
            time_base: None,
            profile: Some("Main 10".into()),
            level: Some("5.1".into()),
            bit_depth: Some(10),
            chroma_subsampling: ChromaSubsampling::default(),
            color: ColorMetadata {
                primaries: ColorPrimaries::Bt2020,
                transfer: TransferCharacteristics::Pq,
                matrix: MatrixCoefficients::Bt2020Ncl,
                full_range: false,
            },
            is_hdr: true,
            language: None,
            title: None,
            is_default: true,
            is_forced: false,
        }],
        audio_streams: Vec::new(),
        subtitle_streams: Vec::new(),
    };
    let mut controls = ControlState::default();
    let eval = evaluate_auto_profiles(&info, false, "mkv");
    let applied = apply_profile_overrides(&mut controls, &eval.overrides);
    assert!(!applied.is_empty());

    let (resp, actions) = dispatch_ipc_command(
        &IpcCommand::CycleRenderer {
            target: Some("hq".into()),
        },
        Some(9),
        &mut controls,
        1.0,
        Some(120.0),
        false,
    );
    assert_eq!(resp.error, "success");
    assert_eq!(
        actions,
        vec![ControlAction::SwitchRenderer(RendererKind::WgpuHighQuality)]
    );

    let (resp, actions) = dispatch_ipc_command(
        &IpcCommand::SetProperty {
            name: "sub-delay".into(),
            value: IpcValue::Float(0.25),
        },
        Some(10),
        &mut controls,
        1.0,
        Some(120.0),
        false,
    );
    assert_eq!(resp.error, "success");
    assert_eq!(actions, vec![ControlAction::SetSubtitleDelay(250)]);
    assert_eq!(controls.quality.scaler, ScalerKind::Spline36);
}

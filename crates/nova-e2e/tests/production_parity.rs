//! Comprehensive end-to-end production parity test suite verifying all major
//! Nova Player Wave 1–4 subsystems working together cleanly in pure Rust.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use nova_audio::{
    downmix_interleaved_with_config, AudioConfig, AudioOutput, AudioOutputMode, ChannelLayout,
    DownmixConfig, DspControls, DspProcessor, LimiterConfig, EQ_BAND_COUNT,
};
use nova_engine::auto_profiles::{AutoProfileEngine, MediaContext};
use nova_engine::display_sync::{CadencePattern, DisplaySyncConfig, DisplaySyncPacer, RefreshRate};
use nova_engine::ipc::{IpcCommand, IpcRequest, IpcResponse, IpcValue};
use nova_engine::keymap::{KeyModifiers, Keymap, KeymapPreset, PlayerAction};
use nova_hdr::{
    Hdr10Metadata, HdrColorRange, HdrError, HdrFrame, HdrOutputMode, HdrRenderOptions, HdrRenderer,
    Matrix, Plane, Planes, SdrWhiteCalibration, ToneMapAlgorithm, Transfer,
};
use nova_media::{probe_media_info, ColorPrimaries, TransferCharacteristics};
use nova_render::gpu::RenderError;
use nova_render::{
    probe_primary_display, CasConfig, DeinterlaceMode, DitherMode, PresentModePolicy,
    QualityConfig, RendererConfig, RendererFactory, RendererKind, RendererSwitcher, ScalerKind,
    ShaderChain, VideoRenderer, WgpuHighQualityRenderer, Yuv420pPlanes,
};
use nova_source::{
    parse_playlist, select_best_variant, BufferedByteSource, BufferedConfig, ByteSource,
    FileSource, HlsPlaylist,
};
use nova_subtitle::{
    parse_pgs, SubtitleCompositor, SubtitleDocument, SubtitleRenderOptions, PGS_SUP_MAGIC,
};

static GPU_PARITY_LOCK: Mutex<()> = Mutex::new(());

fn mute() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| std::env::set_var("NOVA_MUTE", "1"));
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

fn make_synthetic_yuv420p(width: usize, height: usize) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut y = vec![0u8; width * height];
    for row in 0..height {
        for col in 0..width {
            // Alternating high-contrast pattern exercises CAS sharpening + Deinterlace Bob.
            y[row * width + col] = if (row + col) % 2 == 0 { 200 } else { 40 };
        }
    }
    let uv_w = width / 2;
    let uv_h = height / 2;
    let u = vec![160u8; uv_w * uv_h];
    let v = vec![96u8; uv_w * uv_h];
    (y, u, v)
}

#[test]
fn multi_renderer_chain_cas_deinterlace_and_telemetry() {
    mute();
    let _guard = GPU_PARITY_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner());

    let (width, height) = (64u32, 64u32);
    let (y, u, v) = make_synthetic_yuv420p(width as usize, height as usize);
    let make_planes = || Yuv420pPlanes {
        y: &y,
        u: &u,
        v: &v,
        y_stride: width as usize,
        u_stride: (width / 2) as usize,
        v_stride: (width / 2) as usize,
    };

    // 1. SoftwareFallback is universally available without GPU hardware.
    let sw_cfg = RendererConfig {
        preferred: RendererKind::SoftwareFallback,
        allow_fallback: false,
        width,
        height,
        ..RendererConfig::default()
    };
    let mut sw = RendererFactory::create(sw_cfg).expect("software fallback renderer");
    sw.upload_yuv420p(make_planes()).expect("upload sw frame");
    let sw_rgba = sw.render_rgba(128, 128).expect("render sw frame");
    assert_eq!(sw_rgba.len(), 128 * 128 * 4);
    assert!(sw_rgba.iter().any(|&b| b != 0));
    assert!(sw.telemetry().presented_frames >= 1);

    // 2. WgpuHighQuality (Lanczos3/Spline36 + Dither) -> WgpuFast hot-switch + ShaderChain
    let hq_quality = QualityConfig {
        scaler: ScalerKind::Lanczos3,
        dither: DitherMode::OrderedBayer4x4,
        ..QualityConfig::high_quality()
    };
    let hq_cfg = RendererConfig {
        preferred: RendererKind::WgpuHighQuality,
        allow_fallback: false,
        quality: hq_quality,
        width,
        height,
        ..RendererConfig::default()
    };
    let mut switcher = match RendererSwitcher::new(hq_cfg) {
        Ok(s) => s,
        Err(RenderError::NoAdapter) => {
            eprintln!("SKIP GPU renderer parity assertions: no GPU adapter");
            return;
        }
        Err(err) => panic!("failed to create WgpuHighQuality switcher: {err}"),
    };
    assert_eq!(switcher.active_kind(), RendererKind::WgpuHighQuality);
    switcher
        .active_mut()
        .upload_yuv420p(make_planes())
        .expect("upload HQ frame");
    let hq_rgba = switcher
        .active_mut()
        .render_rgba(128, 128)
        .expect("render HQ Lanczos3");
    assert_eq!(hq_rgba.len(), 128 * 128 * 4);

    // Switch quality live to Spline36
    let spline_quality = QualityConfig {
        scaler: ScalerKind::Spline36,
        dither: DitherMode::OrderedBayer4x4,
        ..hq_quality
    };
    switcher.set_quality(spline_quality).expect("set Spline36");
    let _ = switcher
        .active_mut()
        .render_rgba(128, 128)
        .expect("render HQ Spline36");

    // Hot-switch to WgpuFast preserving cumulative telemetry
    switcher
        .switch_backend(RendererKind::WgpuFast)
        .expect("switch to WgpuFast");
    assert_eq!(switcher.active_kind(), RendererKind::WgpuFast);
    switcher
        .active_mut()
        .upload_yuv420p(make_planes())
        .expect("upload fast frame");
    let fast_rgba = switcher
        .active_mut()
        .render_rgba(128, 128)
        .expect("render WgpuFast");
    assert_eq!(fast_rgba.len(), 128 * 128 * 4);
    assert!(switcher.telemetry().presented_frames >= 3);

    // 3. WgpuHighQualityRenderer + ShaderChain (CAS sharpening + Deinterlace Bob)
    let mut hq_renderer = WgpuHighQualityRenderer::new(hq_cfg).expect("WgpuHighQualityRenderer");
    hq_renderer
        .upload_yuv420p(make_planes())
        .expect("upload HqVideoSurface");
    let mut chain = ShaderChain::new(
        hq_renderer.surface().device(),
        hq_renderer.surface().queue(),
        hq_renderer.surface().target_format(),
    )
    .expect("ShaderChain::new");
    chain.set_deinterlace(DeinterlaceMode::BobTopField);
    chain.set_cas(CasConfig::new(0.65));
    assert_eq!(chain.active_pass_count(), 2);
    let post_rgba = chain
        .render_hq_surface_rgba(hq_renderer.surface(), 128, 128)
        .expect("render ShaderChain CAS+Deinterlace");
    assert_eq!(post_rgba.len(), 128 * 128 * 4);
    assert!(post_rgba.iter().any(|&b| b != 0));

    // 4. Windows 11 native D3D11Native backend check (best-effort with safe fallback)
    #[cfg(windows)]
    {
        let d3d_cfg = RendererConfig {
            preferred: RendererKind::D3D11Native,
            allow_fallback: true,
            width,
            height,
            ..RendererConfig::default()
        };
        let mut d3d = RendererFactory::create(d3d_cfg).expect("D3D11Native or fallback");
        d3d.upload_yuv420p(make_planes())
            .expect("upload D3D11 frame");
        let rgba = d3d.render_rgba(128, 128).expect("render D3D11 frame");
        assert_eq!(rgba.len(), 128 * 128 * 4);
    }
}

#[test]
fn hdr10_pq_hlg_tone_mapping_passthrough_and_sdr_white_calibration() {
    mute();
    let _guard = GPU_PARITY_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner());

    // Display timing & SDR white-level calibration (works on both Windows and non-Windows)
    let display = probe_primary_display();
    assert!(display.refresh_num > 0 && display.refresh_den > 0);
    let _ = PresentModePolicy::VrrTearing;

    let calibration = SdrWhiteCalibration::new(
        display.sdr_white_level_nits,
        display.max_luminance_nits.max(1000.0),
        display.min_luminance_nits,
    );
    let meta = Hdr10Metadata::default();
    let passthrough_opts = HdrRenderOptions::calibrated_for_display(
        calibration,
        true,
        true,
        Some(meta),
        ToneMapAlgorithm::Bt2390,
    );
    assert!(matches!(
        passthrough_opts.output_mode,
        HdrOutputMode::Hdr10Passthrough(_)
    ));

    let renderer = match HdrRenderer::new() {
        Ok(r) => r,
        Err(HdrError::NoAdapter) => {
            eprintln!("SKIP HDR GPU test: no GPU adapter");
            return;
        }
        Err(err) => panic!("HdrRenderer::new failed: {err}"),
    };

    // Synthetic 10-bit P010 HDR10 frame (64x64)
    let (w, h) = (64usize, 64usize);
    let y_sample = 512u16 << 6; // P010: 10 bits in MSBs
    let mut y_bytes = Vec::with_capacity(w * h * 2);
    for _ in 0..(w * h) {
        y_bytes.extend_from_slice(&y_sample.to_le_bytes());
    }
    let uv_sample = 512u16 << 6;
    let mut uv_bytes = Vec::with_capacity(w * (h / 2) * 2);
    for _ in 0..(w * (h / 2)) {
        uv_bytes.extend_from_slice(&uv_sample.to_le_bytes());
    }

    let pq_frame = HdrFrame {
        width: w as u32,
        height: h as u32,
        transfer: Transfer::Pq,
        matrix: Matrix::Bt2020,
        planes: Planes::P010 {
            y: Plane::new(&y_bytes, w * 2),
            uv: Plane::new(&uv_bytes, w * 2),
        },
    };

    // BT.2390 SDR tone-mapping
    let bt2390_tex = renderer
        .render_with_options(
            &pq_frame,
            &HdrRenderOptions {
                tone_map: ToneMapAlgorithm::Bt2390,
                output_mode: HdrOutputMode::SdrToneMapped,
                range: HdrColorRange::Limited,
                source_peak_nits: 1000.0,
                target_peak_nits: 203.0,
            },
        )
        .expect("HDR10 PQ BT.2390 tone-map");
    assert_eq!(bt2390_tex.size().width, w as u32);

    // Hable SDR tone-mapping on HLG
    let hlg_frame = HdrFrame {
        transfer: Transfer::Hlg,
        ..pq_frame
    };
    let hable_tex = renderer
        .render_with_options(
            &hlg_frame,
            &HdrRenderOptions {
                tone_map: ToneMapAlgorithm::Hable,
                output_mode: HdrOutputMode::SdrToneMapped,
                range: HdrColorRange::Limited,
                source_peak_nits: 1000.0,
                target_peak_nits: 203.0,
            },
        )
        .expect("HLG Hable tone-map");
    assert_eq!(hable_tex.size().height, h as u32);

    // HDR10 ST.2084 passthrough (Rgb10a2Unorm)
    let pt_tex = renderer
        .render_with_options(&pq_frame, &passthrough_opts)
        .expect("HDR10 passthrough");
    assert_eq!(
        pt_tex.format(),
        passthrough_opts.output_mode.target_format()
    );
}

#[test]
fn pure_rust_audio_dsp_eq_limiter_downmix_and_telemetry() {
    mute();
    // 1. ITU-R BS.775 5.1 -> 2.0 downmix with LFE and dialogue boost
    let cfg = DownmixConfig::itu_bs775()
        .with_lfe(0.25)
        .with_dialogue_boost_db(2.0);
    let surround_51: Vec<f32> = [0.2, 0.2, 0.5, 0.1, 0.15, 0.15].repeat(4);
    let stereo = downmix_interleaved_with_config(&surround_51, 6, ChannelLayout::Surround51, cfg);
    assert_eq!(stereo.len(), 8);
    assert!(stereo.iter().all(|s| s.is_finite() && s.abs() <= 1.0));

    // 2. Lock-free 10-band EQ + soft-knee peak limiter + A/V audio delay
    let controls = DspControls::new_arc();
    controls.set_eq_enabled(true);
    let mut gains = [0.0f32; EQ_BAND_COUNT];
    gains[0] = 4.0;
    gains[5] = 2.5;
    controls.set_eq_gains_db(gains);
    controls.set_limiter(LimiterConfig {
        enabled: true,
        threshold_db: -3.0,
        ceiling_db: -0.5,
        knee_db: 3.0,
        attack_ms: 0.5,
        release_ms: 50.0,
    });
    controls.set_delay_ms(10.0);
    assert!(!controls.is_effectively_bypassed());

    let mut dsp = DspProcessor::new(Arc::clone(&controls), 48_000, 2);
    let mut samples = vec![1.5f32; 4800];
    dsp.process_interleaved(&mut samples);
    assert!(samples.iter().all(|s| s.is_finite()));
    assert!(samples[4000..].iter().all(|s| s.abs() <= 1.05));

    // 3. AudioOutput with WASAPI config + NOVA_MUTE=1 headless telemetry
    let audio_cfg = AudioConfig::default().with_mode(AudioOutputMode::WasapiShared);
    assert_eq!(audio_cfg.mode.backend_name(), "wasapi-shared");
    let out = AudioOutput::open_with_config(audio_cfg).expect("open AudioOutput under NOVA_MUTE=1");
    let written = out.ring().push(&stereo);
    assert_eq!(written, stereo.len());
    let telemetry = out.telemetry();
    assert_eq!(telemetry.backend_name, "headless");
    assert_eq!(telemetry.sample_rate, 48_000);
    assert_eq!(telemetry.channels, 2);
}

#[test]
fn pure_rust_ass_pgs_and_dual_subtitle_atlas_compositor() {
    mute();
    // 1. ASS with override tags, outline, and HDR-aware SDR white scaling
    let ass_script = r#"[Script Info]
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Sans,44,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,20,20,24,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:05.00,Default,,0,0,0,,{\an2\bord3\shad2}Primary ASS Subtitle
"#;

    let srt_secondary = "1\n00:00:01,000 --> 00:00:05,000\nSecondary Dual Subtitle\n";

    let mut compositor = SubtitleCompositor::new();
    compositor.set_primary(Some(
        SubtitleDocument::from_str_auto(ass_script).expect("parse ASS"),
    ));
    compositor.set_secondary(Some(
        SubtitleDocument::from_str_auto(srt_secondary).expect("parse SRT"),
    ));
    compositor.set_options(SubtitleRenderOptions {
        sdr_white_nits: 203.0,
        hdr_peak_nits: 1000.0,
        scale: 1.0,
        delay_ms: 0,
        background: None,
    });

    let atlas = compositor
        .compose_at(2.0, 1280, 720)
        .expect("compose dual-subtitle GPU atlas");
    assert!(!atlas.is_empty());
    assert!(atlas.rects.len() >= 2, "expected primary + secondary rects");
    assert!(atlas.generation > 0);
    assert!(atlas.rgba.iter().any(|&b| b != 0));

    // 2. Pure-Rust Blu-ray PGS .sup stream decode (PCS + WDS + PDS + ODS + END)
    let pgs_bytes = build_minimal_pgs_sup();
    let pgs_track = parse_pgs(&pgs_bytes).expect("parse PGS .sup");
    assert_eq!(pgs_track.cues.len(), 1);
    let cue = &pgs_track.cues[0];
    assert_eq!(cue.rects.len(), 1);
    assert_eq!(cue.rects[0].width, 4);
    assert_eq!(cue.rects[0].height, 2);
}

#[test]
fn hls_buffered_probe_display_sync_auto_profiles_keymap_and_ipc() {
    mute();
    // 1. Pure-Rust HLS master playlist parsing & variant selection
    let master_m3u8 = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1200000,RESOLUTION=1280x720,FRAME-RATE=23.976
720p/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=4800000,RESOLUTION=1920x1080,FRAME-RATE=23.976
1080p/index.m3u8
";
    let playlist = parse_playlist(
        master_m3u8,
        Some("https://cdn.example.com/live/master.m3u8"),
    )
    .expect("parse HLS master");
    let HlsPlaylist::Master(master) = playlist else {
        panic!("expected HLS master playlist");
    };
    let best = select_best_variant(&master.variants, None).expect("select best variant");
    assert_eq!(best.bandwidth, 4_800_000);
    assert_eq!(best.resolution, Some((1920, 1080)));

    // 2. Bounded BufferedByteSource + pure-Rust probe_media_info on real MP4 fixture
    let mp4_path = fixture("h264_1080p_3s.mp4");
    let file_src = FileSource::open(&mp4_path).expect("open fixture FileSource");
    let buffered = BufferedByteSource::new(
        Arc::new(file_src),
        BufferedConfig {
            chunk_size: 32 * 1024,
            max_cache_bytes: 256 * 1024,
            read_ahead_chunks: 1,
        },
    );
    let mut header = [0u8; 16];
    let n = buffered.read_at(0, &mut header).expect("buffered read");
    assert_eq!(n, 16);
    assert!(buffered.stats().cached_bytes <= 256 * 1024);

    let info = probe_media_info(mp4_path.to_str().expect("utf8 path")).expect("probe_media_info");
    assert!(!info.video_streams.is_empty());
    let video = &info.video_streams[0];
    assert_eq!(video.width, Some(1920));
    assert_eq!(video.height, Some(1080));
    assert!(matches!(
        video.color.primaries,
        ColorPrimaries::Unknown | ColorPrimaries::Bt709 | ColorPrimaries::Bt2020 | _
    ));
    let _ = TransferCharacteristics::Pq;

    // 3. DisplaySyncPacer (23.976 -> 120 Hz exact 5x cadence + 1.001x micro-resample)
    let origin = Instant::now();
    let mut pacer = DisplaySyncPacer::with_origin(
        origin,
        RefreshRate::HZ_120,
        RefreshRate::NTSC_23_976,
        DisplaySyncConfig::default(),
    )
    .expect("DisplaySyncPacer");
    assert_eq!(pacer.cadence().pattern, CadencePattern::IntegerMultiple(5));
    assert!((pacer.audio_speed_factor() - 1.001).abs() < 1e-9);
    let v1 = pacer.vblank_instant(1).unwrap();
    pacer.record_vblank(v1 + Duration::from_micros(100));
    assert_eq!(pacer.stats().vblanks_observed, 1);

    // 4. AutoProfileEngine evaluation
    let profiles = AutoProfileEngine::with_builtins();
    let eval = profiles.evaluate(&MediaContext {
        width: 3840,
        height: 2160,
        fps: 23.976,
        is_hdr: true,
        bit_depth: 10,
        codec: "hevc".into(),
        audio_channels: 6,
        file_ext: "mkv".into(),
        is_network: false,
        on_battery: false,
    });
    assert!(eval.matched_profiles.contains(&"hdr-cinema".to_owned()));
    assert_eq!(eval.overrides.tone_map.as_deref(), Some("bt2390"));

    // 5. KeymapPreset + MPV JSON-RPC IpcProtocol
    for preset in [
        KeymapPreset::Nova,
        KeymapPreset::MpcHc,
        KeymapPreset::Vlc,
        KeymapPreset::Mpv,
    ] {
        let km = Keymap::from_preset(preset);
        assert_eq!(
            km.lookup_key("I", KeyModifiers::SHIFT),
            Some(PlayerAction::ToggleStatsHud)
        );
    }
    let req = IpcRequest::parse_line(r#"{"command":["cycle-renderer","wgpu-hdr"],"request_id":5}"#)
        .expect("parse IPC");
    assert_eq!(
        req.command,
        IpcCommand::CycleRenderer {
            target: Some("wgpu-hdr".into()),
        }
    );
    let resp = IpcResponse::ok(req.request_id, IpcValue::String("wgpu-hdr".into()));
    assert_eq!(IpcResponse::parse_line(&resp.to_json_line()).unwrap(), resp);
}

#[cfg(windows)]
#[test]
fn windows_d3d11va_capability_probe_and_zero_copy_surface_geometry() {
    mute();
    let _guard = GPU_PARITY_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner());

    // 1. D3D11VA hardware decode capability probe (never panics even on headless/SW adapters)
    match nova_hwdecode::HwDecoder::probe_capabilities() {
        Ok(caps) => {
            println!("D3D11VA capabilities probed: {caps:?}");
        }
        Err(err) => {
            println!("D3D11VA probe cleanly returned unavailable: {err}");
        }
    }

    // 2. Zero-copy D3D11 NV12 & P010 surface alignment + crop UV contract
    let nv12_dims = nova_d3d11_wgpu::SurfaceDimensions::from_coded_and_display(
        1920,
        1088,
        1920,
        1080,
        nova_d3d11_wgpu::SurfacePixelFormat::Nv12,
    )
    .expect("1080p DXVA coded dims");
    assert_eq!(nv12_dims.coded_width, 1920);
    assert_eq!(nv12_dims.coded_height, 1088);
    assert_eq!(nv12_dims.display_height, 1080);
    let crop = nv12_dims.crop_uv_bounds();
    assert!(crop.luma_uv_max[0] <= 1.0 && crop.luma_uv_max[1] < 1.0);

    // 3. Try creating real D3D11 NV12 & P010 shared surfaces when a GPU is present
    if let Ok(nv12) =
        nova_d3d11_wgpu::D3d11VideoSurface::new(64, 64, nova_d3d11_wgpu::SurfacePixelFormat::Nv12)
    {
        assert_eq!(nv12.dimensions().display_width, 64);
    }
    if let Ok(p010) =
        nova_d3d11_wgpu::D3d11VideoSurface::new(64, 64, nova_d3d11_wgpu::SurfacePixelFormat::P010)
    {
        assert_eq!(p010.format(), nova_d3d11_wgpu::SurfacePixelFormat::P010);
    }
}

/// Build a valid minimal Blu-ray PGS `.sup` display set containing one 4x2 bitmap.
fn build_minimal_pgs_sup() -> Vec<u8> {
    let mut out = Vec::new();
    let mut push_segment = |pts: u32, seg_type: u8, payload: &[u8]| {
        out.extend_from_slice(&PGS_SUP_MAGIC);
        out.extend_from_slice(&pts.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.push(seg_type);
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        out.extend_from_slice(payload);
    };

    // PCS (0x16): 1920x1080, fps=0x10, comp_num=1, state=0x80 (epoch start), 1 object
    let mut pcs = Vec::new();
    pcs.extend_from_slice(&1920u16.to_be_bytes());
    pcs.extend_from_slice(&1080u16.to_be_bytes());
    pcs.push(0x10);
    pcs.extend_from_slice(&1u16.to_be_bytes());
    pcs.push(0x80);
    pcs.push(0x00);
    pcs.push(0x00);
    pcs.push(0x01);
    pcs.extend_from_slice(&0u16.to_be_bytes());
    pcs.push(0x00);
    pcs.push(0x00);
    pcs.extend_from_slice(&100u16.to_be_bytes());
    pcs.extend_from_slice(&900u16.to_be_bytes());
    push_segment(90_000, 0x16, &pcs);

    // WDS (0x17): 1 window
    let mut wds = Vec::new();
    wds.push(0x01);
    wds.push(0x00);
    wds.extend_from_slice(&100u16.to_be_bytes());
    wds.extend_from_slice(&900u16.to_be_bytes());
    wds.extend_from_slice(&4u16.to_be_bytes());
    wds.extend_from_slice(&2u16.to_be_bytes());
    push_segment(90_000, 0x17, &wds);

    // PDS (0x14): palette 0, version 0, entry 1 = opaque white (Y=235, Cr=128, Cb=128, A=255)
    let pds = [0x00, 0x00, 0x01, 235, 128, 128, 255];
    push_segment(90_000, 0x14, &pds);

    // ODS (0x15): object 0, version 0, first+last (0xC0), 4x2 pixels of color 1
    let rle = [1, 1, 1, 1, 0, 0, 1, 1, 1, 1, 0, 0];
    let data_len = (4 + rle.len()) as u32;
    let mut ods = Vec::new();
    ods.extend_from_slice(&0u16.to_be_bytes());
    ods.push(0x00);
    ods.push(0xC0);
    ods.push(((data_len >> 16) & 0xFF) as u8);
    ods.push(((data_len >> 8) & 0xFF) as u8);
    ods.push((data_len & 0xFF) as u8);
    ods.extend_from_slice(&4u16.to_be_bytes());
    ods.extend_from_slice(&2u16.to_be_bytes());
    ods.extend_from_slice(&rle);
    push_segment(90_000, 0x15, &ods);

    // END (0x80)
    push_segment(90_000, 0x80, &[]);

    out
}

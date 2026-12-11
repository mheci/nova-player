//! MPV-style `Shift+I` performance, renderer, audio, and Windows D3D11VA
//! hardware-decode telemetry HUD (plus `--probe-hw` report formatting).

use nova_audio::AudioTelemetry;
use nova_engine::KeymapPreset;
use nova_hdr::ToneMapAlgorithm;
use nova_media_playback::ClockMode;
use nova_render::{
    DeinterlaceMode, DisplayTimingInfo, PresentModePolicy, RenderTelemetry, RendererCapabilities,
    VideoEq,
};

use crate::cli::tone_map_name;
use crate::controls::{AbLoopState, EqPreset};
use crate::hw_pipeline::DecodeBackendStatus;

/// Cross-platform summary of GPU hardware video decode capabilities probed via
/// `nova-hwdecode` (`ID3D11VideoDevice` on Windows; clean N/A fallback on
/// non-Windows platforms).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HwProbeSummary {
    pub available: bool,
    pub adapter: String,
    pub h264: bool,
    pub hevc_main: bool,
    pub hevc_main10: bool,
    pub vp9: bool,
    pub av1: bool,
    pub shared_nv12: bool,
    pub shared_p010: bool,
    pub reported_profiles: u32,
    pub status_note: String,
}

impl HwProbeSummary {
    /// Probe the current host's D3D11VA capabilities without panicking on
    /// unsupported GPUs or non-Windows platforms.
    pub fn probe() -> Self {
        #[cfg(windows)]
        {
            match nova_hwdecode::HwDecoder::probe_capabilities() {
                Ok(caps) => Self {
                    available: true,
                    adapter: caps.adapter.clone(),
                    h264: caps.supports(
                        nova_hwdecode::Codec::H264,
                        nova_hwdecode::OutputFormat::Nv12,
                    ),
                    hevc_main: caps.supports(
                        nova_hwdecode::Codec::Hevc,
                        nova_hwdecode::OutputFormat::Nv12,
                    ),
                    hevc_main10: caps.supports_hevc_main10(),
                    vp9: caps.supports_vp9(),
                    av1: caps.supports_av1(),
                    shared_nv12: caps.shared_nv12_supported,
                    shared_p010: caps.shared_p010_supported,
                    reported_profiles: caps.reported_profile_count,
                    status_note: "D3D11VA active".into(),
                },
                Err(error) => Self {
                    available: false,
                    adapter: "unavailable".into(),
                    h264: false,
                    hevc_main: false,
                    hevc_main10: false,
                    vp9: false,
                    av1: false,
                    shared_nv12: false,
                    shared_p010: false,
                    reported_profiles: 0,
                    status_note: error.to_string(),
                },
            }
        }
        #[cfg(not(windows))]
        {
            Self {
                available: false,
                adapter: "non-Windows".into(),
                h264: false,
                hevc_main: false,
                hevc_main10: false,
                vp9: false,
                av1: false,
                shared_nv12: false,
                shared_p010: false,
                reported_profiles: 0,
                status_note: "D3D11VA is Windows-only".into(),
            }
        }
    }

    pub fn codec_summary(&self) -> String {
        if !self.available {
            return format!("unavailable ({})", self.status_note);
        }
        let flag = |name: &str, ok: bool| {
            if ok {
                format!("{name}:yes")
            } else {
                format!("{name}:no")
            }
        };
        format!(
            "{} {} {} {} {} | zero-copy NV12:{} P010:{}",
            flag("H264", self.h264),
            flag("HEVC8", self.hevc_main),
            flag("HEVC10", self.hevc_main10),
            flag("VP9", self.vp9),
            flag("AV1", self.av1),
            if self.shared_nv12 { "yes" } else { "no" },
            if self.shared_p010 { "yes" } else { "no" },
        )
    }
}

/// Complete live telemetry snapshot rendered by the `Shift+I` HUD.
#[derive(Clone, Debug)]
pub struct HudSnapshot {
    pub file_name: String,
    pub media_time: f64,
    pub duration: Option<f64>,
    pub paused: bool,
    pub clock_mode: ClockMode,
    pub video_codec: Option<String>,
    pub video_size: Option<(u32, u32)>,
    pub audio_codec: Option<String>,
    pub active_audio_track: Option<u32>,
    pub audio_track_count: usize,
    pub render: RenderTelemetry,
    pub achieved_fps: f64,
    pub display_refresh_hz: f64,
    pub tone_map: ToneMapAlgorithm,
    pub video_eq: VideoEq,
    pub audio: Option<AudioTelemetry>,
    pub audio_delay_ms: f32,
    pub eq_preset: EqPreset,
    pub limiter_enabled: bool,
    pub replay_gain_enabled: bool,
    pub ab_loop: AbLoopState,
    pub hw_caps: HwProbeSummary,
    pub decode_status: DecodeBackendStatus,
    pub display_timing: DisplayTimingInfo,
    pub present_policy: PresentModePolicy,
    pub display_sync_enabled: bool,
    pub display_sync_speed: f64,
    pub cas_sharpness: f32,
    pub deinterlace: DeinterlaceMode,
    pub custom_shader_count: usize,
    pub subtitle_status: String,
    pub matched_profiles: Vec<String>,
    pub keymap_preset: KeymapPreset,
    pub osd_status: Option<String>,
}

/// Format all lines for the MPV-style `Shift+I` telemetry HUD (also used in
/// tests and text diagnostics).
pub fn format_hud_lines(s: &HudSnapshot) -> Vec<String> {
    let mut lines = Vec::with_capacity(14);
    let dur_str = s
        .duration
        .map(|d| format!("{d:.2}s"))
        .unwrap_or_else(|| "live".into());
    let state_label = if s.paused { "PAUSED" } else { "PLAYING" };
    let clock_label = match s.clock_mode {
        ClockMode::AudioMaster => "audio-master",
        ClockMode::MonotonicWall => "monotonic-wall",
    };
    lines.push(format!(
        "File: {}  [{state_label}]  {:.2}s / {dur_str}  clock={clock_label}",
        s.file_name, s.media_time
    ));

    let vcodec = s.video_codec.as_deref().unwrap_or("none");
    let vsize = s
        .video_size
        .map(|(w, h)| format!("{w}x{h}"))
        .unwrap_or_else(|| "audio-only".into());
    lines.push(format!(
        "Video: {vcodec} {vsize} -> {}x{}  FPS: {:.2} / {:.1} Hz",
        s.render.target_width, s.render.target_height, s.achieved_fps, s.display_refresh_hz
    ));

    lines.push(format!(
        "Renderer: {}  scaler={}  dither={}  deband={}  present={} ({})",
        s.render.renderer.name(),
        s.render.scaler.name(),
        s.render.dither.name(),
        if s.render.deband_enabled { "on" } else { "off" },
        s.render.present_mode.name(),
        s.present_policy.name(),
    ));

    lines.push(format!(
        "Post-FX: CAS={:.2}  deinterlace={}  custom-shaders={}  display-sync={} ({:.5}x)",
        s.cas_sharpness,
        s.deinterlace.name(),
        s.custom_shader_count,
        if s.display_sync_enabled { "on" } else { "off" },
        s.display_sync_speed,
    ));

    lines.push(format!(
        "Display: {} {}x{} @ {:.3} Hz ({}/{})  HDR={} (active={})  peak={:.0} nits  SDR-white={:.0} nits  VRR={}",
        s.display_timing.display_name,
        s.display_timing.width,
        s.display_timing.height,
        s.display_timing.refresh_hz(),
        s.display_timing.refresh_num,
        s.display_timing.refresh_den,
        if s.display_timing.hdr_supported { "yes" } else { "no" },
        if s.display_timing.hdr_active { "yes" } else { "no" },
        s.display_timing.max_luminance_nits,
        s.display_timing.sdr_white_level_nits,
        if s.display_timing.vrr_tearing_supported { "yes" } else { "no" },
    ));

    lines.push(format!(
        "Color: {} {}  HDR={}  tone-map={}  MPO={}",
        s.render.color_matrix.name(),
        s.render.color_range.name(),
        s.render.hdr_mode.name(),
        tone_map_name(s.tone_map),
        if s.render.mpo_active {
            "HW-Overlay"
        } else {
            "Composed"
        },
    ));

    let eq = s.video_eq.clamped();
    let eq_label = if eq.is_neutral() {
        "neutral (bypass)".into()
    } else {
        format!(
            "B={:+.2} C={:.2} S={:.2} G={:.2}",
            eq.brightness, eq.contrast, eq.saturation, eq.gamma
        )
    };
    lines.push(format!("Video EQ: {eq_label}"));

    lines.push(format!(
        "Timings (ms): upload={:.2} (avg {:.2})  render={:.2} (avg {:.2})  present={:.2} (avg {:.2})",
        s.render.upload_us as f64 / 1000.0,
        s.render.avg_upload_us as f64 / 1000.0,
        s.render.render_us as f64 / 1000.0,
        s.render.avg_render_us as f64 / 1000.0,
        s.render.present_us as f64 / 1000.0,
        s.render.avg_present_us as f64 / 1000.0,
    ));

    lines.push(format!(
        "Frames: presented={}  dropped={}  delayed={}  rebuilds={}",
        s.render.presented_frames,
        s.render.dropped_frames,
        s.render.delayed_frames,
        s.render.rebuilds
    ));

    if let Some(audio) = &s.audio {
        let fallback = if audio.exclusive_fallback {
            " [exclusive->shared]"
        } else {
            ""
        };
        lines.push(format!(
            "Audio: {} ({}){}  {} ch @ {} Hz {} ({}b)  lat={:.1}ms  underruns={}",
            audio.backend_name,
            audio.device_name,
            fallback,
            audio.channels,
            audio.sample_rate,
            audio.sample_format,
            audio.bit_depth,
            audio.buffer_latency_ms,
            audio.underrun_count,
        ));
    } else {
        lines.push("Audio: disabled / silent clock".into());
    }

    let acodec = s.audio_codec.as_deref().unwrap_or("none");
    let track_label = match s.active_audio_track {
        Some(id) => format!("#{id} ({} avail)", s.audio_track_count),
        None => format!("none ({} avail)", s.audio_track_count),
    };
    lines.push(format!(
        "Audio DSP: codec={acodec} track={track_label}  EQ={}  RG={}  limiter={}  delay={:+.0}ms",
        s.eq_preset.name(),
        if s.replay_gain_enabled { "on" } else { "off" },
        if s.limiter_enabled { "on" } else { "off" },
        s.audio_delay_ms
    ));

    let loop_label = match s.ab_loop {
        AbLoopState::Off => "off".into(),
        AbLoopState::PointA(a) => format!("A={a:.2}s -> (awaiting B)"),
        AbLoopState::Active(ab) => format!("{:.2}s -> {:.2}s", ab.start, ab.end),
    };
    lines.push(format!("A-B Loop: {loop_label}"));

    lines.push(format!(
        "Decode Path: {}  |  HW Caps ({}): {}",
        s.decode_status.hud_label(),
        s.hw_caps.adapter,
        s.hw_caps.codec_summary()
    ));

    lines.push(format!("Subtitles: {}", s.subtitle_status));

    let profiles_str = if s.matched_profiles.is_empty() {
        "none".to_owned()
    } else {
        s.matched_profiles.join(", ")
    };
    lines.push(format!(
        "Profiles: {profiles_str}  |  Keymap: {}",
        s.keymap_preset.name()
    ));

    if let Some(note) = &s.osd_status {
        lines.push(format!("Status: {note}"));
    }
    lines
}

/// Format the `--probe-hw` CLI capability report combining D3D11VA profiles,
/// DXGI 1.6 display timing/HDR/VRR info, and probed multi-renderer backends.
pub fn format_hw_probe_report(hw: &HwProbeSummary, renderers: &[RendererCapabilities]) -> String {
    let display = nova_render::probe_primary_display();
    format_hw_probe_report_with_display(hw, renderers, &display)
}

/// Format the `--probe-hw` report with an explicit [`DisplayTimingInfo`].
pub fn format_hw_probe_report_with_display(
    hw: &HwProbeSummary,
    renderers: &[RendererCapabilities],
    display: &DisplayTimingInfo,
) -> String {
    let mut out = String::new();
    out.push_str("=== Nova GPU Player Hardware Probe ===\n");
    out.push_str(&format!(
        "D3D11VA adapter: {} (profiles={}, {})\n",
        hw.adapter, hw.reported_profiles, hw.status_note
    ));
    out.push_str(&format!("D3D11VA codecs:  {}\n", hw.codec_summary()));
    out.push_str(&format!(
        "Display (DXGI):  {} {}x{} @ {:.3} Hz ({}/{}) {}bpc | HDR supported={} active={} max={:.0} nits min={:.4} nits SDR-white={:.0} nits | VRR-tearing={}\n",
        display.display_name,
        display.width,
        display.height,
        display.refresh_hz(),
        display.refresh_num,
        display.refresh_den,
        display.bits_per_color,
        display.hdr_supported,
        display.hdr_active,
        display.max_luminance_nits,
        display.min_luminance_nits,
        display.sdr_white_level_nits,
        display.vrr_tearing_supported,
    ));
    out.push_str("Renderers:\n");
    for cap in renderers {
        out.push_str(&format!(
            "  - {:<18} {} | hq_scalers={} hdr10={} d3d11_vp={} flip={} tearing={} max_tex={}\n",
            cap.kind.name(),
            cap.name,
            cap.supports_hq_scalers,
            cap.supports_hdr10_passthrough,
            cap.supports_d3d11_video_processor,
            cap.supports_dxgi_flip_model,
            cap.supports_tearing,
            cap.max_texture_dimension
        ));
    }
    out
}

/// Render the MPV-style `Shift+I` stats overlay with `egui`.
pub fn draw_hud(ctx: &egui::Context, snapshot: &HudSnapshot) {
    let lines = format_hud_lines(snapshot);
    egui::Area::new(egui::Id::unique("nova_shift_i_hud"))
        .fixed_pos(egui::pos2(14.0, 14.0))
        .interactable(false)
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(egui::Color32::from_rgba_unmultiplied(10, 12, 16, 215))
                .stroke(egui::Stroke::new(
                    1.0,
                    egui::Color32::from_rgba_unmultiplied(90, 140, 220, 140),
                ))
                .corner_radius(egui::CornerRadius::same(6))
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new("Nova Player Telemetry (Shift+I)")
                            .monospace()
                            .strong()
                            .size(13.0)
                            .color(egui::Color32::from_rgb(130, 195, 255)),
                    );
                    ui.separator();
                    for line in &lines {
                        ui.label(
                            egui::RichText::new(line)
                                .monospace()
                                .size(11.5)
                                .color(egui::Color32::from_rgb(235, 240, 248)),
                        );
                    }
                });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use nova_audio::{AudioOutputMode, AudioSampleFormat};
    use nova_render::{PresentModeLabel, RendererKind, ScalerKind};

    fn sample_snapshot() -> HudSnapshot {
        HudSnapshot {
            file_name: "demo_4k_hdr.mkv".into(),
            media_time: 12.34,
            duration: Some(120.0),
            paused: false,
            clock_mode: ClockMode::AudioMaster,
            video_codec: Some("hevc".into()),
            video_size: Some((3840, 2160)),
            audio_codec: Some("flac".into()),
            active_audio_track: Some(2),
            audio_track_count: 3,
            render: RenderTelemetry {
                renderer: RendererKind::WgpuHighQuality,
                scaler: ScalerKind::Lanczos3,
                present_mode: PresentModeLabel::Fifo,
                source_width: 3840,
                source_height: 2160,
                target_width: 1920,
                target_height: 1080,
                upload_us: 450,
                render_us: 1200,
                present_us: 300,
                total_frame_us: 1950,
                avg_upload_us: 420,
                avg_render_us: 1150,
                avg_present_us: 290,
                presented_frames: 240,
                dropped_frames: 1,
                delayed_frames: 2,
                rebuilds: 1,
                ..RenderTelemetry::default()
            },
            achieved_fps: 59.94,
            display_refresh_hz: 60.0,
            tone_map: ToneMapAlgorithm::Bt2390,
            video_eq: VideoEq::neutral(),
            audio: Some(AudioTelemetry {
                backend_name: "wasapi-exclusive".into(),
                device_name: "Speakers (Realtek)".into(),
                requested_mode: AudioOutputMode::WasapiExclusive,
                active_mode: AudioOutputMode::WasapiExclusive,
                exclusive_fallback: false,
                sample_rate: 48_000,
                channels: 2,
                sample_format: AudioSampleFormat::F32,
                bit_depth: 32,
                buffer_latency_ms: 10.0,
                underrun_count: 0,
                overrun_count: 0,
                device_recoveries: 0,
                dsp_bypassed: false,
            }),
            audio_delay_ms: 25.0,
            eq_preset: EqPreset::Cinema,
            limiter_enabled: true,
            replay_gain_enabled: true,
            ab_loop: AbLoopState::PointA(5.0),
            hw_caps: HwProbeSummary {
                available: true,
                adapter: "RTX 4060".into(),
                h264: true,
                hevc_main: true,
                hevc_main10: true,
                vp9: true,
                av1: true,
                shared_nv12: true,
                shared_p010: true,
                reported_profiles: 27,
                status_note: "D3D11VA active".into(),
            },
            decode_status: DecodeBackendStatus::HwD3d11VaZeroCopy {
                codec: "HEVC",
                format: "P010",
                reconfigures: 0,
            },
            display_timing: DisplayTimingInfo::fallback_60hz(),
            present_policy: PresentModePolicy::VSync,
            display_sync_enabled: true,
            display_sync_speed: 1.001,
            cas_sharpness: 0.5,
            deinterlace: DeinterlaceMode::BobTopField,
            custom_shader_count: 1,
            subtitle_status: "en.ass (1 tracks, delay=+0ms)".into(),
            matched_profiles: vec!["hdr-cinema".into()],
            keymap_preset: KeymapPreset::Mpv,
            osd_status: Some("Scaler: lanczos3".into()),
        }
    }

    #[test]
    fn hud_lines_include_render_audio_dsp_loop_and_hw_caps() {
        let lines = format_hud_lines(&sample_snapshot());
        let joined = lines.join("\n");
        assert!(joined.contains("demo_4k_hdr.mkv"));
        assert!(joined.contains("wgpu-high-quality"));
        assert!(joined.contains("scaler=lanczos3"));
        assert!(joined.contains("tone-map=bt.2390"));
        assert!(joined.contains("wasapi-exclusive"));
        assert!(joined.contains("EQ=cinema"));
        assert!(joined.contains("delay=+25ms"));
        assert!(joined.contains("A=5.00s"));
        assert!(joined.contains("HEVC10:yes"));
        assert!(joined.contains("AV1:yes"));
        assert!(joined.contains("Status: Scaler: lanczos3"));
    }

    #[test]
    fn hw_probe_report_formats_codecs_and_renderers() {
        let hw = HwProbeSummary::probe();
        let report = format_hw_probe_report(&hw, &[]);
        assert!(report.contains("Nova GPU Player Hardware Probe"));
        assert!(report.contains("D3D11VA adapter:"));
    }
}

//! Power-user integration for `nova-gpu-player`:
//! - Pure-Rust HTTP/HTTPS & HLS (`.m3u8`) remote source opening with strict URL redaction
//! - Conditional `AutoProfileEngine` evaluation from `MediaInfo`
//! - PNG screenshot encoding (`F5` rendered / `Shift+F5` source)
//! - MPV-compatible JSON-RPC `IpcCommand` dispatch into [`ControlState`]

use std::collections::BTreeMap;
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use nova_audio::AudioOutputMode;
use nova_engine::{
    redact_sensitive, AutoProfileEngine, IpcCommand, IpcResponse, IpcValue, MediaContext,
    ProfileEvaluation, ResolvedOverrides, ScreenshotMode,
};
use nova_media::{MediaInfo, MediaSession};
use nova_render::{CasConfig, DeinterlaceMode, HqVideoSurface, QualityConfig, ShaderChain};
use nova_source::redact::redact_url;
use nova_source::{BufferedByteSource, BufferedConfig, HlsSegmentSource, HttpRangeSource};

use crate::cli::{
    parse_audio_mode, parse_dither_mode, parse_renderer_kind, parse_scaler_kind, parse_tone_map,
    tone_map_name,
};
use crate::controls::{ControlAction, ControlState, EqPreset};

/// True when `target` is an HTTP or HTTPS URL.
pub fn is_remote_url(target: &str) -> bool {
    let lower = target.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// True when `target` looks like an HLS playlist URL (`.m3u8`).
pub fn is_hls_url(target: &str) -> bool {
    let without_query = target.split(['?', '#']).next().unwrap_or(target);
    without_query.to_ascii_lowercase().ends_with(".m3u8")
}

/// Redacted human-readable display label for HUD, window title, and logs.
/// Never leaks query tokens, credentials, full remote URLs, or magnet URIs.
pub fn redacted_display_name(target: &str) -> String {
    if is_remote_url(target) {
        return redact_url(target);
    }
    if target
        .trim_start()
        .to_ascii_lowercase()
        .starts_with("magnet:")
    {
        return redact_sensitive(target);
    }
    Path::new(target)
        .file_name()
        .and_then(|n| n.to_str())
        .map(redact_sensitive)
        .unwrap_or_else(|| "<media>".into())
}

/// Open an HTTP/HTTPS or HLS (`.m3u8`) remote stream using `nova-source`
/// (`HlsSegmentSource` or `HttpRangeSource` wrapped in a bounded-memory
/// `BufferedByteSource`) and hand it to pure-Rust [`MediaSession::open_source`].
///
/// All error messages strictly redact URLs and credentials.
pub fn open_remote_media_session(url: &str) -> Result<MediaSession, String> {
    let safe = redact_url(url);
    if !is_remote_url(url) {
        return Err(format!("unsupported remote scheme for {safe}"));
    }
    if is_hls_url(url) {
        let hls = HlsSegmentSource::open(url).map_err(|err| {
            format!(
                "HLS open failed ({safe}): {}",
                redact_sensitive(&err.to_string())
            )
        })?;
        let buffered = BufferedByteSource::from_source(hls, BufferedConfig::default());
        MediaSession::open_source(Box::new(buffered), Some("mp4")).map_err(|err| {
            format!(
                "HLS demux failed ({safe}): {}",
                redact_sensitive(&err.to_string())
            )
        })
    } else {
        let http = HttpRangeSource::open(url).map_err(|err| {
            format!(
                "HTTP open failed ({safe}): {}",
                redact_sensitive(&err.to_string())
            )
        })?;
        let buffered = BufferedByteSource::from_source(http, BufferedConfig::default());
        let ext_hint = url
            .split(['?', '#'])
            .next()
            .and_then(|base| Path::new(base).extension())
            .and_then(|ext| ext.to_str());
        MediaSession::open_source(Box::new(buffered), ext_hint).map_err(|err| {
            format!(
                "HTTP demux failed ({safe}): {}",
                redact_sensitive(&err.to_string())
            )
        })
    }
}

/// Build a [`MediaContext`] from probed pure-Rust [`MediaInfo`] for
/// [`AutoProfileEngine`] evaluation.
pub fn media_context_from_info(
    info: &MediaInfo,
    is_network: bool,
    file_ext: impl Into<String>,
) -> MediaContext {
    let video = info.video_streams.first();
    let audio = info.audio_streams.first();
    MediaContext {
        width: video.and_then(|v| v.width).unwrap_or(1920),
        height: video.and_then(|v| v.height).unwrap_or(1080),
        fps: video.and_then(|v| v.fps).unwrap_or(24.0),
        is_hdr: video.is_some_and(|v| v.is_hdr),
        bit_depth: video.and_then(|v| v.bit_depth).unwrap_or(8),
        codec: video.map(|v| v.codec.clone()).unwrap_or_default(),
        audio_channels: audio
            .and_then(|a| a.channels)
            .map(|c| c.min(u16::from(u8::MAX)) as u8)
            .unwrap_or(2),
        file_ext: file_ext.into(),
        is_network,
        on_battery: false,
    }
}

/// Evaluate Nova's built-in conditional auto-profiles against [`MediaInfo`].
pub fn evaluate_auto_profiles(
    info: &MediaInfo,
    is_network: bool,
    file_ext: &str,
) -> ProfileEvaluation {
    let engine = AutoProfileEngine::with_builtins();
    let ctx = media_context_from_info(info, is_network, file_ext.to_owned());
    engine.evaluate(&ctx)
}

/// Apply merged [`ResolvedOverrides`] from [`AutoProfileEngine`] onto
/// [`ControlState`], returning the list of applied override keys.
pub fn apply_profile_overrides(
    controls: &mut ControlState,
    overrides: &ResolvedOverrides,
) -> Vec<&'static str> {
    let mut applied = Vec::new();
    if let Some(renderer) = &overrides.renderer {
        if let Ok(kind) = parse_renderer_kind(renderer) {
            controls.renderer = kind;
            applied.push("renderer");
        }
    }
    if let Some(scaler) = &overrides.scaler {
        if let Ok(kind) = parse_scaler_kind(scaler) {
            controls.quality.scaler = kind;
            applied.push("scaler");
        }
    }
    if let Some(dither) = &overrides.dither {
        if let Ok(mode) = parse_dither_mode(dither) {
            controls.quality.dither = mode;
            applied.push("dither");
        }
    }
    if let Some(deband) = overrides.deband {
        controls.quality.deband.enabled = deband;
        applied.push("deband");
    }
    if let Some(tone_map) = &overrides.tone_map {
        if let Ok(algo) = parse_tone_map(tone_map) {
            controls.tone_map = algo;
            applied.push("tone_map");
        }
    }
    if let Some(audio_mode) = &overrides.audio_output_mode {
        if let Ok(mode) = parse_audio_mode(audio_mode) {
            controls.audio_mode = mode;
            applied.push("audio_output_mode");
        }
    }
    if let Some(eq_name) = &overrides.eq_preset {
        let preset = match eq_name.trim().to_ascii_lowercase().as_str() {
            "flat" => Some(EqPreset::Flat),
            "dialogue" | "dialogue-boost" => Some(EqPreset::DialogueBoost),
            "bass" | "bass-boost" => Some(EqPreset::BassBoost),
            "cinema" => Some(EqPreset::Cinema),
            "night" | "night-mode" => Some(EqPreset::NightMode),
            _ => None,
        };
        if let Some(p) = preset {
            controls.eq_preset = p;
            applied.push("eq_preset");
        }
    }
    if let Some(sync) = &overrides.display_sync {
        let lower = sync.trim().to_ascii_lowercase();
        controls.display_sync = !matches!(lower.as_str(), "off" | "audio" | "false" | "0");
        applied.push("display_sync");
    }
    applied
}

/// Encode tightly packed RGBA8 pixels as a lossless PNG file on disk.
pub fn save_rgba_png(
    path: impl AsRef<Path>,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<(), String> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "screenshot dimensions overflow".to_owned())?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err(format!(
            "invalid RGBA screenshot buffer: expected {expected} bytes for {width}x{height}, got {}",
            rgba.len()
        ));
    }
    let path = path.as_ref();
    let file = File::create(path)
        .map_err(|err| format!("could not create screenshot '{}': {err}", path.display()))?;
    let writer = BufWriter::new(file);
    let mut encoder = png::Encoder::new(writer, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut png_writer = encoder
        .write_header()
        .map_err(|err| format!("PNG header failed: {err}"))?;
    png_writer
        .write_image_data(rgba)
        .map_err(|err| format!("PNG write failed: {err}"))?;
    Ok(())
}

/// Capture an offscreen GPU-rendered frame through [`HqVideoSurface`] +
/// [`ShaderChain`] (CAS + Deinterlace + custom WGSL hooks) and write it to PNG.
///
/// When `include_post_process` is `false` (`Shift+F5` source capture), captures
/// at source resolution without post-processing hooks.
#[allow(clippy::too_many_arguments)]
pub fn capture_hq_screenshot_png(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    frame: &nova_playback::VideoFrame,
    quality: QualityConfig,
    cas_sharpness: f32,
    deinterlace: DeinterlaceMode,
    include_post_process: bool,
    target_size: (u32, u32),
    out_path: impl AsRef<Path>,
) -> Result<(u32, u32), String> {
    let src_w = u32::try_from(frame.width).map_err(|_| "frame width overflow".to_owned())?;
    let src_h = u32::try_from(frame.height).map_err(|_| "frame height overflow".to_owned())?;
    let (out_w, out_h) = if include_post_process {
        (target_size.0.max(1), target_size.1.max(1))
    } else {
        (src_w, src_h)
    };
    let mut surface = HqVideoSurface::new(
        device,
        queue,
        src_w,
        src_h,
        wgpu::TextureFormat::Rgba8Unorm,
        quality,
    )
    .map_err(|err| err.to_string())?;
    surface
        .upload(nova_render::Yuv420pPlanes {
            y: &frame.y,
            u: &frame.u,
            v: &frame.v,
            y_stride: frame.stride,
            u_stride: frame.width / 2,
            v_stride: frame.width / 2,
        })
        .map_err(|err| err.to_string())?;

    let rgba = if include_post_process {
        let mut chain = ShaderChain::new(device, queue, wgpu::TextureFormat::Rgba8Unorm)
            .map_err(|err| err.to_string())?;
        chain.set_deinterlace(deinterlace);
        chain.set_cas(CasConfig::new(cas_sharpness));
        chain
            .render_hq_surface_rgba(&surface, out_w, out_h)
            .map_err(|err| err.to_string())?
    } else {
        surface
            .render_rgba(out_w, out_h)
            .map_err(|err| err.to_string())?
    };

    save_rgba_png(out_path, out_w, out_h, &rgba)?;
    Ok((out_w, out_h))
}

/// Dispatch an MPV-compatible JSON-RPC [`IpcCommand`] into [`ControlState`],
/// returning the structured [`IpcResponse`] and any resulting [`ControlAction`]s
/// for the player/renderer loop to execute.
pub fn dispatch_ipc_command(
    command: &IpcCommand,
    request_id: Option<u64>,
    controls: &mut ControlState,
    media_time: f64,
    duration: Option<f64>,
    paused: bool,
) -> (IpcResponse, Vec<ControlAction>) {
    let mut actions = Vec::new();
    match command {
        IpcCommand::GetProperty { name } => {
            let val = match name.as_str() {
                "pause" => Some(IpcValue::Bool(paused)),
                "time-pos" => Some(IpcValue::Float(media_time)),
                "duration" => duration.map(IpcValue::Float).or(Some(IpcValue::Null)),
                "volume" => Some(IpcValue::Float(f64::from(controls.volume * 100.0))),
                "mute" => Some(IpcValue::Bool(controls.muted)),
                "renderer" => Some(IpcValue::String(controls.renderer.name().to_owned())),
                "scaler" => Some(IpcValue::String(controls.quality.scaler.name().to_owned())),
                "dither" => Some(IpcValue::String(controls.quality.dither.name().to_owned())),
                "deband" => Some(IpcValue::Bool(controls.quality.deband.enabled)),
                "tone-map" => Some(IpcValue::String(
                    tone_map_name(controls.tone_map).to_owned(),
                )),
                "cas" | "cas-sharpness" => Some(IpcValue::Float(f64::from(controls.cas_sharpness))),
                "deinterlace" => Some(IpcValue::String(controls.deinterlace.name().to_owned())),
                "audio-delay" => Some(IpcValue::Float(f64::from(controls.audio_delay_ms) / 1000.0)),
                "sub-visibility" => Some(IpcValue::Bool(controls.subtitles_visible)),
                "sub-delay" => Some(IpcValue::Float(controls.subtitle_delay_ms as f64 / 1000.0)),
                "display-sync" => Some(IpcValue::Bool(controls.display_sync)),
                "keymap" => Some(IpcValue::String(controls.keymap_preset.name().to_owned())),
                _ => None,
            };
            let resp = match val {
                Some(v) => IpcResponse::ok(request_id, v),
                None => IpcResponse::err(request_id, format!("property unavailable: {name}")),
            };
            (resp, actions)
        }
        IpcCommand::SetProperty { name, value } => {
            let res: Result<(), String> = match name.as_str() {
                "pause" => {
                    if let Some(want_pause) = value.as_bool() {
                        if want_pause != paused {
                            actions.push(ControlAction::TogglePause);
                        }
                        Ok(())
                    } else {
                        Err("pause expects bool".into())
                    }
                }
                "volume" => {
                    if let Some(pct) = value.as_f64() {
                        controls.volume = (pct as f32 / 100.0).clamp(0.0, 1.5);
                        actions.push(ControlAction::SetVolume(controls.volume));
                        Ok(())
                    } else {
                        Err("volume expects number (0..150)".into())
                    }
                }
                "mute" => {
                    if let Some(m) = value.as_bool() {
                        controls.muted = m;
                        actions.push(ControlAction::SetMute(m));
                        Ok(())
                    } else {
                        Err("mute expects bool".into())
                    }
                }
                "cas" | "cas-sharpness" => {
                    if let Some(s) = value.as_f64() {
                        controls.cas_sharpness = (s as f32).clamp(0.0, 1.0);
                        actions.push(ControlAction::UpdateCas(controls.cas_sharpness));
                        Ok(())
                    } else {
                        Err("cas expects number (0.0..=1.0)".into())
                    }
                }
                "sub-visibility" => {
                    if let Some(vis) = value.as_bool() {
                        controls.subtitles_visible = vis;
                        actions.push(ControlAction::ToggleSubtitles(vis));
                        Ok(())
                    } else {
                        Err("sub-visibility expects bool".into())
                    }
                }
                "sub-delay" => {
                    if let Some(secs) = value.as_f64() {
                        controls.subtitle_delay_ms = (secs * 1000.0).round() as i64;
                        actions.push(ControlAction::SetSubtitleDelay(controls.subtitle_delay_ms));
                        Ok(())
                    } else {
                        Err("sub-delay expects seconds".into())
                    }
                }
                "audio-delay" => {
                    if let Some(secs) = value.as_f64() {
                        controls.audio_delay_ms = (secs as f32 * 1000.0).clamp(-2000.0, 2000.0);
                        actions.push(ControlAction::ApplyDsp);
                        Ok(())
                    } else {
                        Err("audio-delay expects seconds".into())
                    }
                }
                "deband" => {
                    if let Some(en) = value.as_bool() {
                        controls.quality.deband.enabled = en;
                        actions.push(ControlAction::UpdateQuality(controls.quality));
                        Ok(())
                    } else {
                        Err("deband expects bool".into())
                    }
                }
                _ => Err(format!("unsupported property: {name}")),
            };
            let resp = match res {
                Ok(()) => IpcResponse::ok(request_id, IpcValue::Null),
                Err(msg) => IpcResponse::err(request_id, msg),
            };
            (resp, actions)
        }
        IpcCommand::Play => {
            if paused {
                actions.push(ControlAction::TogglePause);
            }
            (IpcResponse::ok(request_id, IpcValue::Null), actions)
        }
        IpcCommand::Pause => {
            if !paused {
                actions.push(ControlAction::TogglePause);
            }
            (IpcResponse::ok(request_id, IpcValue::Null), actions)
        }
        IpcCommand::TogglePause => {
            actions.push(ControlAction::TogglePause);
            (IpcResponse::ok(request_id, IpcValue::Null), actions)
        }
        IpcCommand::Seek { seconds, relative } => {
            if *relative {
                actions.push(ControlAction::SeekRelative(*seconds));
            } else {
                actions.push(ControlAction::SeekAbsolute(seconds.max(0.0)));
            }
            (IpcResponse::ok(request_id, IpcValue::Null), actions)
        }
        IpcCommand::FrameStep { backward: false } => {
            actions.push(ControlAction::StepForward);
            (IpcResponse::ok(request_id, IpcValue::Null), actions)
        }
        IpcCommand::FrameStep { backward: true } => {
            actions.push(ControlAction::SeekRelative(-0.04));
            (IpcResponse::ok(request_id, IpcValue::Null), actions)
        }
        IpcCommand::AbLoop { start, end, clear } => {
            if *clear {
                controls.ab_loop = crate::controls::AbLoopState::Off;
                actions.push(ControlAction::ClearAbLoop);
                (IpcResponse::ok(request_id, IpcValue::Null), actions)
            } else if let (Some(a), Some(b)) = (start, end) {
                match nova_media_playback::AbLoop::new(*a, *b) {
                    Ok(ab) => {
                        controls.ab_loop = crate::controls::AbLoopState::Active(ab);
                        actions.push(ControlAction::SetAbLoop(ab));
                        (IpcResponse::ok(request_id, IpcValue::Null), actions)
                    }
                    Err(err) => (IpcResponse::err(request_id, err.to_string()), actions),
                }
            } else {
                (
                    IpcResponse::err(request_id, "ab-loop requires start+end or clear=true"),
                    actions,
                )
            }
        }
        IpcCommand::CycleRenderer { target } => {
            let next = match target {
                Some(name) => match parse_renderer_kind(name) {
                    Ok(k) => k,
                    Err(e) => return (IpcResponse::err(request_id, e), actions),
                },
                None => crate::controls::next_renderer(controls.renderer),
            };
            controls.renderer = next;
            actions.push(ControlAction::SwitchRenderer(next));
            (
                IpcResponse::ok(request_id, IpcValue::String(next.name().to_owned())),
                actions,
            )
        }
        IpcCommand::CycleScaler { target } => {
            let next = match target {
                Some(name) => match parse_scaler_kind(name) {
                    Ok(s) => s,
                    Err(e) => return (IpcResponse::err(request_id, e), actions),
                },
                None => crate::controls::next_scaler(controls.quality.scaler),
            };
            controls.quality.scaler = next;
            actions.push(ControlAction::UpdateQuality(controls.quality));
            (
                IpcResponse::ok(request_id, IpcValue::String(next.name().to_owned())),
                actions,
            )
        }
        IpcCommand::SetEq { parameter, value } => {
            let v = *value as f32;
            match parameter.to_ascii_lowercase().as_str() {
                "brightness" => controls.quality.video_eq.brightness = v.clamp(-1.0, 1.0),
                "contrast" => controls.quality.video_eq.contrast = v.clamp(0.0, 3.0),
                "saturation" => controls.quality.video_eq.saturation = v.clamp(0.0, 3.0),
                "gamma" => controls.quality.video_eq.gamma = v.clamp(0.1, 4.0),
                other => {
                    return (
                        IpcResponse::err(request_id, format!("unknown EQ parameter: {other}")),
                        actions,
                    );
                }
            }
            actions.push(ControlAction::UpdateQuality(controls.quality));
            (IpcResponse::ok(request_id, IpcValue::Null), actions)
        }
        IpcCommand::SetAudioDelay { seconds } => {
            controls.audio_delay_ms = (*seconds as f32 * 1000.0).clamp(-2000.0, 2000.0);
            actions.push(ControlAction::ApplyDsp);
            (IpcResponse::ok(request_id, IpcValue::Null), actions)
        }
        IpcCommand::Screenshot { mode } => {
            match mode {
                ScreenshotMode::Source => actions.push(ControlAction::ScreenshotSource),
                ScreenshotMode::Rendered => {
                    actions.push(ControlAction::ScreenshotRendered);
                }
            }
            (IpcResponse::ok(request_id, IpcValue::Null), actions)
        }
        IpcCommand::LoadFile { target, .. } => {
            let safe = redacted_display_name(target);
            (
                IpcResponse::err(
                    request_id,
                    format!("dynamic loadfile not yet wired for '{safe}'"),
                ),
                actions,
            )
        }
        IpcCommand::Quit { .. } => {
            actions.push(ControlAction::Quit);
            (IpcResponse::ok(request_id, IpcValue::Null), actions)
        }
        IpcCommand::GetStats => {
            let mut map = BTreeMap::new();
            map.insert("time-pos".into(), IpcValue::Float(media_time));
            map.insert("pause".into(), IpcValue::Bool(paused));
            map.insert(
                "renderer".into(),
                IpcValue::String(controls.renderer.name().to_owned()),
            );
            map.insert(
                "scaler".into(),
                IpcValue::String(controls.quality.scaler.name().to_owned()),
            );
            map.insert(
                "cas".into(),
                IpcValue::Float(f64::from(controls.cas_sharpness)),
            );
            map.insert(
                "deinterlace".into(),
                IpcValue::String(controls.deinterlace.name().to_owned()),
            );
            map.insert(
                "audio-mode".into(),
                IpcValue::String(format!("{}", controls.audio_mode)),
            );
            map.insert(
                "sub-visibility".into(),
                IpcValue::Bool(controls.subtitles_visible),
            );
            (IpcResponse::ok(request_id, IpcValue::Object(map)), actions)
        }
    }
}

/// Convert an `AudioOutputMode` string for display when needed.
pub fn audio_mode_label(mode: AudioOutputMode) -> String {
    mode.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nova_media::{
        ChromaSubsampling, ColorMetadata, ColorPrimaries, MatrixCoefficients,
        TransferCharacteristics, VideoStreamInfo,
    };

    #[test]
    fn redacts_remote_urls_and_credentials_in_display_names() {
        let secret = "https://alice:hunter2@cdn.example.com/private/stream.m3u8?token=supersecret";
        assert!(is_remote_url(secret));
        assert!(is_hls_url(secret));
        let display = redacted_display_name(secret);
        assert!(!display.contains("hunter2"));
        assert!(!display.contains("supersecret"));
        assert!(!display.contains("alice"));
    }

    #[test]
    fn auto_profiles_evaluate_hdr_media_info_and_apply_overrides() {
        let info = MediaInfo {
            container_format: "mp4".into(),
            file_size: Some(100_000_000),
            duration_seconds: Some(3600.0),
            overall_bitrate_bps: Some(25_000_000),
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
        let eval = evaluate_auto_profiles(&info, false, "mkv");
        assert!(
            eval.matched_profiles.iter().any(|p| p == "hdr-cinema"),
            "expected hdr-cinema to match 4K HDR10 stream, got {:?}",
            eval.matched_profiles
        );
        let mut controls = ControlState::default();
        let applied = apply_profile_overrides(&mut controls, &eval.overrides);
        assert!(!applied.is_empty());
    }

    #[test]
    fn ipc_command_dispatch_updates_state_and_emits_actions() {
        let mut controls = ControlState::default();
        let (resp, actions) = dispatch_ipc_command(
            &IpcCommand::SetProperty {
                name: "cas".into(),
                value: IpcValue::Float(0.75),
            },
            Some(1),
            &mut controls,
            10.0,
            Some(60.0),
            false,
        );
        assert_eq!(resp.error, "success");
        assert!((controls.cas_sharpness - 0.75).abs() < 1e-6);
        assert_eq!(actions, vec![ControlAction::UpdateCas(0.75)]);

        let (resp, actions) = dispatch_ipc_command(
            &IpcCommand::CycleScaler {
                target: Some("lanczos3".into()),
            },
            Some(2),
            &mut controls,
            10.0,
            Some(60.0),
            false,
        );
        assert_eq!(resp.error, "success");
        assert_eq!(controls.quality.scaler, nova_render::ScalerKind::Lanczos3);
        assert_eq!(
            actions,
            vec![ControlAction::UpdateQuality(controls.quality)]
        );

        let (resp, actions) = dispatch_ipc_command(
            &IpcCommand::Screenshot {
                mode: ScreenshotMode::Rendered,
            },
            Some(3),
            &mut controls,
            10.0,
            Some(60.0),
            false,
        );
        assert_eq!(resp.error, "success");
        assert_eq!(actions, vec![ControlAction::ScreenshotRendered]);

        let (stats_resp, _) = dispatch_ipc_command(
            &IpcCommand::GetStats,
            Some(4),
            &mut controls,
            12.5,
            Some(60.0),
            true,
        );
        assert_eq!(stats_resp.error, "success");
        assert!(matches!(stats_resp.data, Some(IpcValue::Object(_))));
    }

    #[test]
    fn png_screenshot_encoder_writes_valid_png_signature() {
        let temp = std::env::temp_dir().join("nova_gpu_player_test_shot.png");
        let rgba = vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        save_rgba_png(&temp, 2, 2, &rgba).unwrap();
        let bytes = std::fs::read(&temp).unwrap();
        let _ = std::fs::remove_file(&temp);
        assert_eq!(&bytes[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
    }
}

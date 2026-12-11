//! Pure-Rust CLI argument parsing for `gpu_player`.

use nova_audio::AudioOutputMode;
use nova_engine::KeymapPreset;
use nova_hdr::ToneMapAlgorithm;
use nova_render::{
    DeinterlaceMode, DitherMode, PresentModePolicy, QualityConfig, RendererKind, ScalerKind,
};

use crate::hw_pipeline::HwDecodeMode;

/// Parsed CLI configuration for `gpu_player`.
#[derive(Clone, Debug, PartialEq)]
pub struct CliArgs {
    pub path: Option<String>,
    pub seconds: f64,
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub renderer: RendererKind,
    pub scaler: ScalerKind,
    pub dither: DitherMode,
    pub tone_map: ToneMapAlgorithm,
    pub audio_mode: AudioOutputMode,
    pub no_audio: bool,
    pub audio_only: bool,
    pub show_hud: bool,
    pub probe_hw: bool,
    /// Custom WGSL post-processing shader hooks (`--shader <path>`, repeatable).
    pub custom_shaders: Vec<String>,
    /// AMD FidelityFX CAS-inspired sharpening strength (`0.0..=1.0`).
    pub cas_sharpness: f32,
    /// Deinterlace pass mode (`off | bob-top | bob-bottom | weave`).
    pub deinterlace: DeinterlaceMode,
    /// Present synchronization policy (`vsync | low-latency | vrr`).
    pub present_mode: PresentModePolicy,
    /// Enable MPV-style rational display-sync pacing (`--display-sync`).
    pub display_sync: bool,
    /// Windows D3D11VA hardware decode policy (`auto | off`).
    pub hwdecode: HwDecodeMode,
    /// Explicit external subtitle files (`--sub <path>`, repeatable for dual subs).
    pub subtitle_paths: Vec<String>,
    /// Initial subtitle timing offset in milliseconds (`--sub-delay <ms>`).
    pub subtitle_delay_ms: i64,
    /// Enable conditional auto-profiles from `MediaInfo` (`--auto-profiles`).
    pub auto_profiles: bool,
    /// Keyboard preset (`nova | mpc | vlc | mpv`).
    pub keymap: KeymapPreset,
}

impl Default for CliArgs {
    fn default() -> Self {
        #[cfg(windows)]
        let default_audio_mode = AudioOutputMode::WasapiShared;
        #[cfg(not(windows))]
        let default_audio_mode = AudioOutputMode::CpalFallback;

        Self {
            path: None,
            seconds: 10.0,
            width: 1920,
            height: 1080,
            x: 2560,
            y: 217,
            renderer: RendererKind::Auto,
            scaler: ScalerKind::Spline36,
            dither: DitherMode::OrderedBayer4x4,
            tone_map: ToneMapAlgorithm::Bt2390,
            audio_mode: default_audio_mode,
            no_audio: false,
            audio_only: false,
            show_hud: false,
            probe_hw: false,
            custom_shaders: Vec::new(),
            cas_sharpness: 0.0,
            deinterlace: DeinterlaceMode::Off,
            present_mode: PresentModePolicy::VSync,
            display_sync: false,
            hwdecode: HwDecodeMode::Auto,
            subtitle_paths: Vec::new(),
            subtitle_delay_ms: 0,
            auto_profiles: false,
            keymap: KeymapPreset::Nova,
        }
    }
}

impl CliArgs {
    /// Build a [`QualityConfig`] initialized from these CLI flags.
    pub fn quality_config(&self) -> QualityConfig {
        let mut q = QualityConfig::high_quality();
        q.scaler = self.scaler;
        q.dither = self.dither;
        q
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliOutcome {
    Help,
    Error(String),
}

pub fn usage() -> &'static str {
    "usage: gpu_player [<file|url>] [OPTIONS]\n\
     \n\
     Options:\n\
       --seconds <N>              Exit automatically after N seconds (default: 10)\n\
       --width <N>                Window client width in pixels (default: 1920)\n\
       --height <N>               Window client height in pixels (default: 1080)\n\
       --x <N>                    Window X origin (default: 2560)\n\
       --y <N>                    Window Y origin (default: 217)\n\
       --renderer <MODE>          auto | hq | fast | d3d11 | sw (default: auto)\n\
       --scaler <FILTER>          bilinear | bicubic | lanczos3 | spline36 (default: spline36)\n\
       --dither <MODE>            none | bayer | triangular (default: bayer)\n\
       --tone-map <ALGO>          bt2390 | hable | reinhard | clip | shoulder (default: bt2390)\n\
       --cas <0.0..=1.0>          Contrast Adaptive Sharpening strength (default: 0.0)\n\
       --deinterlace <MODE>       off | bob-top | bob-bottom | weave (default: off)\n\
       --shader <PATH>            Load custom WGSL post-processing hook (repeatable)\n\
       --present-mode <MODE>      vsync | low-latency | vrr (default: vsync)\n\
       --display-sync             Enable MPV-style rational display-sync pacing\n\
       --hwdecode <MODE>          auto | off (D3D11VA zero-copy HW decode, default: auto)\n\
       --sub <PATH>               Load external subtitle (.ass/.srt/.vtt/.sup, repeatable)\n\
       --sub-delay <MS>           Initial subtitle timing delay in ms (default: 0)\n\
       --auto-profiles            Evaluate conditional auto-profiles from MediaInfo\n\
       --keymap <PRESET>          nova | mpc | vlc | mpv (default: nova)\n\
       --audio-mode <MODE>        shared | exclusive | cpal (default: shared on Win11)\n\
       --no-audio                 Disable audio decoding (monotonic wall-clock playback)\n\
       --audio-only               Disable video decoding (audio-only playback)\n\
       --hud, --stats             Start with the MPV-style Shift+I telemetry HUD open\n\
       --probe-hw                 Probe Windows D3D11VA + DXGI display + renderer caps and exit\n\
       -h, --help                 Show this help text\n\
     \n\
     Hotkeys (MPC-HC / VLC / MPV parity):\n\
       Space        Play / Pause              .            Step forward 1 frame (paused)\n\
       Left/Right   Seek -/+ 5 s              L            Cycle A-B loop (A -> B -> Off)\n\
       Shift+I      Toggle telemetry HUD      R            Cycle renderer backend\n\
       S            Cycle scaler kernel       D            Cycle dithering mode\n\
       C            Cycle CAS sharpening      I            Cycle deinterlace mode\n\
       B            Toggle debanding          T            Cycle HDR tone-map algorithm\n\
       V / J        Toggle / cycle subtitles  Z / X        Subtitle delay -/+ 100 ms\n\
       F5/Shift+F5  PNG screenshot (ren/src)  1-8 / 0      Video EQ / reset\n\
       E            Cycle 10-band audio EQ    G            Toggle ReplayGain / limiter\n\
       [ / ]        Audio delay -/+ 25 ms     Backspace    Reset audio delay to 0 ms\n\
       A            Cycle audio track         M / Up / Dn  Mute / Volume\n\
       Esc          Close"
}

pub fn parse_renderer_kind(value: &str) -> Result<RendererKind, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(RendererKind::Auto),
        "hq" | "high" | "wgpu-hq" | "wgpu-high-quality" => Ok(RendererKind::WgpuHighQuality),
        "fast" | "wgpu-fast" => Ok(RendererKind::WgpuFast),
        "d3d11" | "d3d11-native" | "native" => Ok(RendererKind::D3D11Native),
        "sw" | "software" | "software-fallback" => Ok(RendererKind::SoftwareFallback),
        other => Err(format!(
            "invalid --renderer '{other}' (expected auto|hq|fast|d3d11|sw)"
        )),
    }
}

pub fn parse_scaler_kind(value: &str) -> Result<ScalerKind, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "bilinear" => Ok(ScalerKind::Bilinear),
        "bicubic" | "catmull-rom" | "bicubic-catmull-rom" => Ok(ScalerKind::BicubicCatmullRom),
        "lanczos" | "lanczos3" => Ok(ScalerKind::Lanczos3),
        "spline36" | "spline" => Ok(ScalerKind::Spline36),
        other => Err(format!(
            "invalid --scaler '{other}' (expected bilinear|bicubic|lanczos3|spline36)"
        )),
    }
}

pub fn parse_dither_mode(value: &str) -> Result<DitherMode, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "none" | "off" => Ok(DitherMode::None),
        "bayer" | "bayer4x4" | "ordered" => Ok(DitherMode::OrderedBayer4x4),
        "triangular" | "tpdf" => Ok(DitherMode::Triangular),
        other => Err(format!(
            "invalid --dither '{other}' (expected none|bayer|triangular)"
        )),
    }
}

pub fn parse_tone_map(value: &str) -> Result<ToneMapAlgorithm, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "bt2390" | "bt.2390" => Ok(ToneMapAlgorithm::Bt2390),
        "hable" | "uncharted2" => Ok(ToneMapAlgorithm::Hable),
        "reinhard" => Ok(ToneMapAlgorithm::Reinhard),
        "clip" => Ok(ToneMapAlgorithm::Clip),
        "shoulder" | "exponential" => Ok(ToneMapAlgorithm::ExponentialShoulder),
        other => Err(format!(
            "invalid --tone-map '{other}' (expected bt2390|hable|reinhard|clip|shoulder)"
        )),
    }
}

pub fn parse_audio_mode(value: &str) -> Result<AudioOutputMode, String> {
    AudioOutputMode::from_env_str(value)
        .ok_or_else(|| format!("invalid --audio-mode '{value}' (expected shared|exclusive|cpal)"))
}

pub fn parse_deinterlace_mode(value: &str) -> Result<DeinterlaceMode, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => Ok(DeinterlaceMode::Off),
        "bob-top" | "bob_top" | "bob-top-field" | "top" => Ok(DeinterlaceMode::BobTopField),
        "bob-bottom" | "bob_bottom" | "bob-bottom-field" | "bottom" => {
            Ok(DeinterlaceMode::BobBottomField)
        }
        "weave" => Ok(DeinterlaceMode::Weave),
        other => Err(format!(
            "invalid --deinterlace '{other}' (expected off|bob-top|bob-bottom|weave)"
        )),
    }
}

pub fn parse_present_mode(value: &str) -> Result<PresentModePolicy, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "vsync" | "fifo" => Ok(PresentModePolicy::VSync),
        "low-latency" | "low_latency" | "mailbox" => Ok(PresentModePolicy::LowLatency),
        "vrr" | "vrr-tearing" | "tearing" | "immediate" => Ok(PresentModePolicy::VrrTearing),
        other => Err(format!(
            "invalid --present-mode '{other}' (expected vsync|low-latency|vrr)"
        )),
    }
}

pub fn parse_hwdecode_mode(value: &str) -> Result<HwDecodeMode, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "auto" | "on" | "d3d11va" => Ok(HwDecodeMode::Auto),
        "off" | "none" | "sw" => Ok(HwDecodeMode::Off),
        other => Err(format!("invalid --hwdecode '{other}' (expected auto|off)")),
    }
}

pub fn parse_keymap_preset(value: &str) -> Result<KeymapPreset, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "nova" => Ok(KeymapPreset::Nova),
        "mpc" | "mpc-hc" | "mpchc" => Ok(KeymapPreset::MpcHc),
        "vlc" => Ok(KeymapPreset::Vlc),
        "mpv" => Ok(KeymapPreset::Mpv),
        other => Err(format!(
            "invalid --keymap '{other}' (expected nova|mpc|vlc|mpv)"
        )),
    }
}

pub fn tone_map_name(algo: ToneMapAlgorithm) -> &'static str {
    match algo {
        ToneMapAlgorithm::Bt2390 => "bt.2390",
        ToneMapAlgorithm::Hable => "hable",
        ToneMapAlgorithm::Reinhard => "reinhard",
        ToneMapAlgorithm::Clip => "clip",
        ToneMapAlgorithm::ExponentialShoulder => "exp-shoulder",
    }
}

/// Parse CLI arguments from an iterator (excluding `argv[0]`).
pub fn parse_args_from<I, S>(iter: I) -> Result<CliArgs, CliOutcome>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = CliArgs::default();
    let mut input = iter.into_iter();
    while let Some(raw) = input.next() {
        let arg = raw.as_ref();
        match arg {
            "--seconds" => {
                let value = input
                    .next()
                    .ok_or_else(|| CliOutcome::Error("--seconds needs a value".into()))?;
                let seconds: f64 = value.as_ref().parse().map_err(|_| {
                    CliOutcome::Error(format!("invalid --seconds value: {}", value.as_ref()))
                })?;
                if !seconds.is_finite() || seconds <= 0.0 {
                    return Err(CliOutcome::Error(
                        "--seconds must be a positive finite number".into(),
                    ));
                }
                args.seconds = seconds;
            }
            "--width" => {
                let value = input
                    .next()
                    .ok_or_else(|| CliOutcome::Error("--width needs a value".into()))?;
                args.width = value.as_ref().parse().map_err(|_| {
                    CliOutcome::Error(format!("invalid --width value: {}", value.as_ref()))
                })?;
            }
            "--height" => {
                let value = input
                    .next()
                    .ok_or_else(|| CliOutcome::Error("--height needs a value".into()))?;
                args.height = value.as_ref().parse().map_err(|_| {
                    CliOutcome::Error(format!("invalid --height value: {}", value.as_ref()))
                })?;
            }
            "--x" => {
                let value = input
                    .next()
                    .ok_or_else(|| CliOutcome::Error("--x needs a value".into()))?;
                args.x = value.as_ref().parse().map_err(|_| {
                    CliOutcome::Error(format!("invalid --x value: {}", value.as_ref()))
                })?;
            }
            "--y" => {
                let value = input
                    .next()
                    .ok_or_else(|| CliOutcome::Error("--y needs a value".into()))?;
                args.y = value.as_ref().parse().map_err(|_| {
                    CliOutcome::Error(format!("invalid --y value: {}", value.as_ref()))
                })?;
            }
            "--renderer" => {
                let value = input
                    .next()
                    .ok_or_else(|| CliOutcome::Error("--renderer needs a value".into()))?;
                args.renderer = parse_renderer_kind(value.as_ref()).map_err(CliOutcome::Error)?;
            }
            "--scaler" => {
                let value = input
                    .next()
                    .ok_or_else(|| CliOutcome::Error("--scaler needs a value".into()))?;
                args.scaler = parse_scaler_kind(value.as_ref()).map_err(CliOutcome::Error)?;
            }
            "--dither" => {
                let value = input
                    .next()
                    .ok_or_else(|| CliOutcome::Error("--dither needs a value".into()))?;
                args.dither = parse_dither_mode(value.as_ref()).map_err(CliOutcome::Error)?;
            }
            "--tone-map" => {
                let value = input
                    .next()
                    .ok_or_else(|| CliOutcome::Error("--tone-map needs a value".into()))?;
                args.tone_map = parse_tone_map(value.as_ref()).map_err(CliOutcome::Error)?;
            }
            "--audio-mode" => {
                let value = input
                    .next()
                    .ok_or_else(|| CliOutcome::Error("--audio-mode needs a value".into()))?;
                args.audio_mode = parse_audio_mode(value.as_ref()).map_err(CliOutcome::Error)?;
            }
            "--shader" => {
                let value = input
                    .next()
                    .ok_or_else(|| CliOutcome::Error("--shader needs a path".into()))?;
                args.custom_shaders.push(value.as_ref().to_owned());
            }
            "--cas" => {
                let value = input
                    .next()
                    .ok_or_else(|| CliOutcome::Error("--cas needs a value in 0.0..=1.0".into()))?;
                let sharpness: f32 = value.as_ref().parse().map_err(|_| {
                    CliOutcome::Error(format!("invalid --cas value: {}", value.as_ref()))
                })?;
                if !sharpness.is_finite() || !(0.0..=1.0).contains(&sharpness) {
                    return Err(CliOutcome::Error(
                        "--cas must be a finite number in 0.0..=1.0".into(),
                    ));
                }
                args.cas_sharpness = sharpness;
            }
            "--deinterlace" => {
                let value = input
                    .next()
                    .ok_or_else(|| CliOutcome::Error("--deinterlace needs a value".into()))?;
                args.deinterlace =
                    parse_deinterlace_mode(value.as_ref()).map_err(CliOutcome::Error)?;
            }
            "--present-mode" => {
                let value = input
                    .next()
                    .ok_or_else(|| CliOutcome::Error("--present-mode needs a value".into()))?;
                args.present_mode =
                    parse_present_mode(value.as_ref()).map_err(CliOutcome::Error)?;
            }
            "--display-sync" => args.display_sync = true,
            "--hwdecode" => {
                let value = input
                    .next()
                    .ok_or_else(|| CliOutcome::Error("--hwdecode needs a value".into()))?;
                args.hwdecode = parse_hwdecode_mode(value.as_ref()).map_err(CliOutcome::Error)?;
            }
            "--sub" => {
                let value = input
                    .next()
                    .ok_or_else(|| CliOutcome::Error("--sub needs a path".into()))?;
                args.subtitle_paths.push(value.as_ref().to_owned());
            }
            "--sub-delay" => {
                let value = input
                    .next()
                    .ok_or_else(|| CliOutcome::Error("--sub-delay needs a value in ms".into()))?;
                args.subtitle_delay_ms = value.as_ref().parse().map_err(|_| {
                    CliOutcome::Error(format!("invalid --sub-delay value: {}", value.as_ref()))
                })?;
            }
            "--auto-profiles" => args.auto_profiles = true,
            "--keymap" => {
                let value = input
                    .next()
                    .ok_or_else(|| CliOutcome::Error("--keymap needs a preset".into()))?;
                args.keymap = parse_keymap_preset(value.as_ref()).map_err(CliOutcome::Error)?;
            }
            "--no-audio" => args.no_audio = true,
            "--audio-only" => args.audio_only = true,
            "--hud" | "--stats" => args.show_hud = true,
            "--probe-hw" => args.probe_hw = true,
            "--help" | "-h" => return Err(CliOutcome::Help),
            other if other.starts_with('-') => {
                return Err(CliOutcome::Error(format!("unknown argument: {other}")));
            }
            other => {
                if args.path.is_some() {
                    return Err(CliOutcome::Error(format!("unexpected extra file: {other}")));
                }
                args.path = Some(other.to_owned());
            }
        }
    }

    if args.width == 0 || args.height == 0 {
        return Err(CliOutcome::Error(
            "window dimensions must be non-zero".into(),
        ));
    }
    if args.no_audio && args.audio_only {
        return Err(CliOutcome::Error(
            "--no-audio and --audio-only cannot both be set".into(),
        ));
    }
    if !args.probe_hw && args.path.is_none() {
        return Err(CliOutcome::Error("missing media file".into()));
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_renderer_scaler_dither_tone_map_and_audio_mode() {
        let args = parse_args_from([
            "movie.mkv",
            "--renderer",
            "d3d11",
            "--scaler",
            "lanczos3",
            "--dither",
            "triangular",
            "--tone-map",
            "hable",
            "--audio-mode",
            "exclusive",
            "--hud",
            "--seconds",
            "30",
        ])
        .unwrap();
        assert_eq!(args.path.as_deref(), Some("movie.mkv"));
        assert_eq!(args.renderer, RendererKind::D3D11Native);
        assert_eq!(args.scaler, ScalerKind::Lanczos3);
        assert_eq!(args.dither, DitherMode::Triangular);
        assert_eq!(args.tone_map, ToneMapAlgorithm::Hable);
        assert_eq!(args.audio_mode, AudioOutputMode::WasapiExclusive);
        assert!(args.show_hud);
        assert!((args.seconds - 30.0).abs() < 1e-9);
    }

    #[test]
    fn probe_hw_does_not_require_media_file() {
        let args = parse_args_from(["--probe-hw"]).unwrap();
        assert!(args.probe_hw);
        assert!(args.path.is_none());
    }

    #[test]
    fn rejects_invalid_flags_and_conflicting_modes() {
        assert!(matches!(
            parse_args_from(["clip.mp4", "--renderer", "vulkan"]),
            Err(CliOutcome::Error(_))
        ));
        assert!(matches!(
            parse_args_from(["clip.mp4", "--scaler", "nearest"]),
            Err(CliOutcome::Error(_))
        ));
        assert!(matches!(
            parse_args_from(["clip.mp4", "--dither", "floyd"]),
            Err(CliOutcome::Error(_))
        ));
        assert!(matches!(
            parse_args_from(["clip.mp4", "--audio-mode", "alsa"]),
            Err(CliOutcome::Error(_))
        ));
        assert!(matches!(
            parse_args_from(["clip.mp4", "--no-audio", "--audio-only"]),
            Err(CliOutcome::Error(_))
        ));
        assert_eq!(parse_args_from(["--help"]), Err(CliOutcome::Help));
    }

    #[test]
    fn parses_all_renderer_and_scaler_variants() {
        for (flag, expected) in [
            ("auto", RendererKind::Auto),
            ("hq", RendererKind::WgpuHighQuality),
            ("fast", RendererKind::WgpuFast),
            ("d3d11", RendererKind::D3D11Native),
            ("sw", RendererKind::SoftwareFallback),
        ] {
            assert_eq!(parse_renderer_kind(flag).unwrap(), expected);
        }
        for (flag, expected) in [
            ("bilinear", ScalerKind::Bilinear),
            ("bicubic", ScalerKind::BicubicCatmullRom),
            ("lanczos3", ScalerKind::Lanczos3),
            ("spline36", ScalerKind::Spline36),
        ] {
            assert_eq!(parse_scaler_kind(flag).unwrap(), expected);
        }
        for (flag, expected) in [
            ("none", DitherMode::None),
            ("bayer", DitherMode::OrderedBayer4x4),
            ("triangular", DitherMode::Triangular),
        ] {
            assert_eq!(parse_dither_mode(flag).unwrap(), expected);
        }
    }
}

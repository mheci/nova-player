//! Interactive hotkey & playback/quality control state machine for
//! `nova-gpu-player` (MPC-HC / VLC / MPV parity, 100% unit-testable without a
//! window).

use nova_audio::{AudioOutputMode, DspControls, LimiterConfig, EQ_BAND_COUNT};
use nova_hdr::ToneMapAlgorithm;
use nova_media_playback::AbLoop;
use nova_render::{DitherMode, QualityConfig, RendererKind, ScalerKind, VideoEq};

use crate::cli::{tone_map_name, CliArgs};

/// Built-in 10-band graphic EQ presets (ISO 31.25 Hz – 16 kHz).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EqPreset {
    #[default]
    Flat,
    DialogueBoost,
    BassBoost,
    Cinema,
    NightMode,
}

impl EqPreset {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Flat => "flat",
            Self::DialogueBoost => "dialogue",
            Self::BassBoost => "bass-boost",
            Self::Cinema => "cinema",
            Self::NightMode => "night-mode",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Flat => Self::DialogueBoost,
            Self::DialogueBoost => Self::BassBoost,
            Self::BassBoost => Self::Cinema,
            Self::Cinema => Self::NightMode,
            Self::NightMode => Self::Flat,
        }
    }

    /// 10-band gain curve in dB matching `nova_audio::EQ_BAND_FREQS`.
    pub const fn gains_db(self) -> [f32; EQ_BAND_COUNT] {
        match self {
            Self::Flat => [0.0; EQ_BAND_COUNT],
            Self::DialogueBoost => [-1.5, -1.0, 0.0, 1.5, 3.0, 4.0, 3.5, 1.5, 0.0, -0.5],
            Self::BassBoost => [4.5, 4.0, 2.5, 1.0, 0.0, 0.0, 0.0, 0.5, 0.5, 0.0],
            Self::Cinema => [3.0, 2.0, 0.5, -0.5, 0.5, 1.5, 2.0, 1.5, 1.0, 0.5],
            Self::NightMode => [-4.0, -2.5, -1.0, 1.0, 2.5, 3.0, 2.0, 0.5, -1.0, -2.0],
        }
    }
}

/// Interactive A-B loop state driven by the `L` hotkey.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum AbLoopState {
    #[default]
    Off,
    /// Point A marked; next `L` press marks Point B and activates the loop.
    PointA(f64),
    /// Active loop wrapping `position >= end` back to `start`.
    Active(AbLoop),
}

impl AbLoopState {
    /// Advance `Off -> PointA(pos) -> Active(A..pos) -> Off`.
    /// If the second mark is not strictly after Point A, returns an error note
    /// and keeps `PointA`.
    pub fn cycle(&mut self, current_time: f64) -> Result<&'static str, String> {
        let pos = if current_time.is_finite() {
            current_time.max(0.0)
        } else {
            0.0
        };
        match *self {
            Self::Off => {
                *self = Self::PointA(pos);
                Ok("A-B loop: point A set")
            }
            Self::PointA(start) => match AbLoop::new(start, pos) {
                Ok(ab) => {
                    *self = Self::Active(ab);
                    Ok("A-B loop: active")
                }
                Err(err) => Err(err.to_string()),
            },
            Self::Active(_) => {
                *self = Self::Off;
                Ok("A-B loop: cleared")
            }
        }
    }
}

/// Logical key abstraction decoupled from `winit` so the entire hotkey table
/// can be unit-tested headlessly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hotkey {
    Escape,
    Space,
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    ArrowDown,
    Backspace,
    Char { ch: char, shift: bool },
}

/// Side-effect command produced by handling a [`Hotkey`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ControlAction {
    None,
    Quit,
    TogglePause,
    SeekRelative(f64),
    StepForward,
    ToggleHud(bool),
    SwitchRenderer(RendererKind),
    UpdateQuality(QualityConfig),
    UpdateToneMap(ToneMapAlgorithm),
    ApplyDsp,
    SetAbLoop(AbLoop),
    ClearAbLoop,
    MarkAbPointA(f64),
    CycleAudioTrack,
    SetVolume(f32),
    SetMute(bool),
}

/// Live UI/player control state synced to renderer, DSP, and HUD.
#[derive(Clone, Debug, PartialEq)]
pub struct ControlState {
    pub hud_visible: bool,
    pub renderer: RendererKind,
    pub quality: QualityConfig,
    pub tone_map: ToneMapAlgorithm,
    pub audio_mode: AudioOutputMode,
    pub eq_preset: EqPreset,
    pub replay_gain_enabled: bool,
    pub limiter_enabled: bool,
    pub audio_delay_ms: f32,
    pub ab_loop: AbLoopState,
    pub volume: f32,
    pub muted: bool,
    pub last_status: Option<String>,
}

impl Default for ControlState {
    fn default() -> Self {
        Self::from_cli(&CliArgs::default())
    }
}

impl ControlState {
    pub fn from_cli(args: &CliArgs) -> Self {
        Self {
            hud_visible: args.show_hud,
            renderer: args.renderer,
            quality: args.quality_config(),
            tone_map: args.tone_map,
            audio_mode: args.audio_mode,
            eq_preset: EqPreset::Flat,
            replay_gain_enabled: false,
            limiter_enabled: true,
            audio_delay_ms: 0.0,
            ab_loop: AbLoopState::Off,
            volume: 1.0,
            muted: false,
            last_status: None,
        }
    }

    /// Push all audio DSP parameters (10-band EQ preset, ReplayGain, limiter,
    /// A/V audio delay) lock-free into [`DspControls`].
    pub fn apply_dsp(&self, dsp: &DspControls) {
        if self.eq_preset == EqPreset::Flat {
            dsp.reset_eq();
        } else {
            dsp.set_eq_enabled(true);
            dsp.set_eq_gains_db(self.eq_preset.gains_db());
        }
        let rg_db = if self.replay_gain_enabled { -3.0 } else { 0.0 };
        dsp.set_replay_gain(rg_db, if self.replay_gain_enabled { 1.0 } else { 0.0 });
        let limiter = LimiterConfig {
            enabled: self.limiter_enabled,
            ..Default::default()
        };
        dsp.set_limiter(limiter);
        dsp.set_delay_ms(self.audio_delay_ms);
    }

    /// Process a logical hotkey at `media_time` and `paused`, updating state
    /// and returning the action for the player/renderer to dispatch.
    pub fn handle_hotkey(&mut self, key: Hotkey, media_time: f64, paused: bool) -> ControlAction {
        match key {
            Hotkey::Escape => ControlAction::Quit,
            Hotkey::Space => ControlAction::TogglePause,
            Hotkey::ArrowLeft => ControlAction::SeekRelative(-5.0),
            Hotkey::ArrowRight => ControlAction::SeekRelative(5.0),
            Hotkey::ArrowUp => {
                self.volume = (self.volume + 0.05).clamp(0.0, 1.5);
                self.last_status = Some(format!("Volume: {:.0}%", self.volume * 100.0));
                ControlAction::SetVolume(self.volume)
            }
            Hotkey::ArrowDown => {
                self.volume = (self.volume - 0.05).clamp(0.0, 1.5);
                self.last_status = Some(format!("Volume: {:.0}%", self.volume * 100.0));
                ControlAction::SetVolume(self.volume)
            }
            Hotkey::Backspace => {
                self.audio_delay_ms = 0.0;
                self.last_status = Some("Audio delay: 0 ms".into());
                ControlAction::ApplyDsp
            }
            Hotkey::Char { ch, shift } => self.handle_char(ch, shift, media_time, paused),
        }
    }

    fn handle_char(
        &mut self,
        ch: char,
        shift: bool,
        media_time: f64,
        paused: bool,
    ) -> ControlAction {
        if shift && ch.eq_ignore_ascii_case(&'i') {
            self.hud_visible = !self.hud_visible;
            self.last_status = Some(format!(
                "Telemetry HUD: {}",
                if self.hud_visible { "on" } else { "off" }
            ));
            return ControlAction::ToggleHud(self.hud_visible);
        }
        match ch.to_ascii_lowercase() {
            '.' => {
                if paused {
                    self.last_status = Some("Step forward 1 frame".into());
                    ControlAction::StepForward
                } else {
                    // MPV behavior: '.' pauses and steps forward one frame.
                    self.last_status = Some("Paused + step forward 1 frame".into());
                    ControlAction::StepForward
                }
            }
            'r' => {
                self.renderer = next_renderer(self.renderer);
                self.last_status = Some(format!("Renderer: {}", self.renderer.name()));
                ControlAction::SwitchRenderer(self.renderer)
            }
            's' => {
                self.quality.scaler = next_scaler(self.quality.scaler);
                self.last_status = Some(format!("Scaler: {}", self.quality.scaler.name()));
                ControlAction::UpdateQuality(self.quality)
            }
            'd' => {
                self.quality.dither = next_dither(self.quality.dither);
                self.last_status = Some(format!("Dither: {}", self.quality.dither.name()));
                ControlAction::UpdateQuality(self.quality)
            }
            'b' => {
                self.quality.deband.enabled = !self.quality.deband.enabled;
                self.last_status = Some(format!(
                    "Deband: {}",
                    if self.quality.deband.enabled {
                        "on"
                    } else {
                        "off"
                    }
                ));
                ControlAction::UpdateQuality(self.quality)
            }
            't' => {
                self.tone_map = next_tone_map(self.tone_map);
                self.last_status = Some(format!("Tone-map: {}", tone_map_name(self.tone_map)));
                ControlAction::UpdateToneMap(self.tone_map)
            }
            '1' => self.adjust_eq(|eq| eq.brightness = (eq.brightness - 0.05).clamp(-1.0, 1.0)),
            '2' => self.adjust_eq(|eq| eq.brightness = (eq.brightness + 0.05).clamp(-1.0, 1.0)),
            '3' => self.adjust_eq(|eq| eq.contrast = (eq.contrast - 0.05).clamp(0.0, 3.0)),
            '4' => self.adjust_eq(|eq| eq.contrast = (eq.contrast + 0.05).clamp(0.0, 3.0)),
            '5' => self.adjust_eq(|eq| eq.saturation = (eq.saturation - 0.05).clamp(0.0, 3.0)),
            '6' => self.adjust_eq(|eq| eq.saturation = (eq.saturation + 0.05).clamp(0.0, 3.0)),
            '7' => self.adjust_eq(|eq| eq.gamma = (eq.gamma - 0.05).clamp(0.1, 4.0)),
            '8' => self.adjust_eq(|eq| eq.gamma = (eq.gamma + 0.05).clamp(0.1, 4.0)),
            '0' => {
                self.quality.video_eq = VideoEq::neutral();
                self.last_status = Some("Video EQ: reset".into());
                ControlAction::UpdateQuality(self.quality)
            }
            'l' => match self.ab_loop.cycle(media_time) {
                Ok(msg) => {
                    self.last_status = Some(msg.to_owned());
                    match self.ab_loop {
                        AbLoopState::Off => ControlAction::ClearAbLoop,
                        AbLoopState::PointA(a) => ControlAction::MarkAbPointA(a),
                        AbLoopState::Active(ab) => ControlAction::SetAbLoop(ab),
                    }
                }
                Err(err) => {
                    self.last_status = Some(format!("A-B loop error: {err}"));
                    ControlAction::None
                }
            },
            '[' | '-' => {
                self.audio_delay_ms = (self.audio_delay_ms - 25.0).clamp(-2000.0, 2000.0);
                self.last_status = Some(format!("Audio delay: {:+.0} ms", self.audio_delay_ms));
                ControlAction::ApplyDsp
            }
            ']' | '+' | '=' => {
                self.audio_delay_ms = (self.audio_delay_ms + 25.0).clamp(-2000.0, 2000.0);
                self.last_status = Some(format!("Audio delay: {:+.0} ms", self.audio_delay_ms));
                ControlAction::ApplyDsp
            }
            'e' => {
                self.eq_preset = self.eq_preset.next();
                self.last_status = Some(format!("Audio EQ: {}", self.eq_preset.name()));
                ControlAction::ApplyDsp
            }
            'g' => {
                self.replay_gain_enabled = !self.replay_gain_enabled;
                self.last_status = Some(format!(
                    "ReplayGain: {} (limiter: {})",
                    if self.replay_gain_enabled {
                        "on"
                    } else {
                        "off"
                    },
                    if self.limiter_enabled { "on" } else { "off" }
                ));
                ControlAction::ApplyDsp
            }
            'a' => {
                self.last_status = Some("Cycling audio track".into());
                ControlAction::CycleAudioTrack
            }
            'm' => {
                self.muted = !self.muted;
                self.last_status = Some(if self.muted {
                    "Muted".into()
                } else {
                    "Unmuted".into()
                });
                ControlAction::SetMute(self.muted)
            }
            _ => ControlAction::None,
        }
    }

    fn adjust_eq(&mut self, f: impl FnOnce(&mut VideoEq)) -> ControlAction {
        f(&mut self.quality.video_eq);
        let eq = self.quality.video_eq;
        self.last_status = Some(format!(
            "Video EQ: B={:+.2} C={:.2} S={:.2} G={:.2}",
            eq.brightness, eq.contrast, eq.saturation, eq.gamma
        ));
        ControlAction::UpdateQuality(self.quality)
    }
}

pub const fn next_renderer(current: RendererKind) -> RendererKind {
    match current {
        RendererKind::Auto | RendererKind::WgpuHighQuality => RendererKind::WgpuFast,
        RendererKind::WgpuFast => RendererKind::D3D11Native,
        RendererKind::D3D11Native => RendererKind::SoftwareFallback,
        RendererKind::SoftwareFallback => RendererKind::WgpuHighQuality,
    }
}

pub const fn next_scaler(current: ScalerKind) -> ScalerKind {
    match current {
        ScalerKind::Bilinear => ScalerKind::BicubicCatmullRom,
        ScalerKind::BicubicCatmullRom => ScalerKind::Lanczos3,
        ScalerKind::Lanczos3 => ScalerKind::Spline36,
        ScalerKind::Spline36 => ScalerKind::Bilinear,
    }
}

pub const fn next_dither(current: DitherMode) -> DitherMode {
    match current {
        DitherMode::None => DitherMode::OrderedBayer4x4,
        DitherMode::OrderedBayer4x4 => DitherMode::Triangular,
        DitherMode::Triangular => DitherMode::None,
    }
}

pub const fn next_tone_map(current: ToneMapAlgorithm) -> ToneMapAlgorithm {
    match current {
        ToneMapAlgorithm::Bt2390 => ToneMapAlgorithm::Hable,
        ToneMapAlgorithm::Hable => ToneMapAlgorithm::Reinhard,
        ToneMapAlgorithm::Reinhard => ToneMapAlgorithm::Clip,
        ToneMapAlgorithm::Clip => ToneMapAlgorithm::ExponentialShoulder,
        ToneMapAlgorithm::ExponentialShoulder => ToneMapAlgorithm::Bt2390,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shift_i_toggles_telemetry_hud() {
        let mut state = ControlState::default();
        assert!(!state.hud_visible);
        assert_eq!(
            state.handle_hotkey(
                Hotkey::Char {
                    ch: 'I',
                    shift: true
                },
                0.0,
                false
            ),
            ControlAction::ToggleHud(true)
        );
        assert!(state.hud_visible);
        // Unshifted 'i' does not toggle the Shift+I HUD.
        assert_eq!(
            state.handle_hotkey(
                Hotkey::Char {
                    ch: 'i',
                    shift: false
                },
                0.0,
                false
            ),
            ControlAction::None
        );
        assert!(state.hud_visible);
        assert_eq!(
            state.handle_hotkey(
                Hotkey::Char {
                    ch: 'i',
                    shift: true
                },
                0.0,
                false
            ),
            ControlAction::ToggleHud(false)
        );
        assert!(!state.hud_visible);
    }

    #[test]
    fn cycles_renderer_scaler_dither_and_tone_map() {
        let mut state = ControlState::default();
        assert_eq!(
            state.handle_hotkey(
                Hotkey::Char {
                    ch: 'r',
                    shift: false
                },
                0.0,
                false
            ),
            ControlAction::SwitchRenderer(RendererKind::WgpuFast)
        );
        assert_eq!(
            state.handle_hotkey(
                Hotkey::Char {
                    ch: 'r',
                    shift: false
                },
                0.0,
                false
            ),
            ControlAction::SwitchRenderer(RendererKind::D3D11Native)
        );
        assert_eq!(
            state.handle_hotkey(
                Hotkey::Char {
                    ch: 'r',
                    shift: false
                },
                0.0,
                false
            ),
            ControlAction::SwitchRenderer(RendererKind::SoftwareFallback)
        );
        assert_eq!(
            state.handle_hotkey(
                Hotkey::Char {
                    ch: 'r',
                    shift: false
                },
                0.0,
                false
            ),
            ControlAction::SwitchRenderer(RendererKind::WgpuHighQuality)
        );

        assert_eq!(state.quality.scaler, ScalerKind::Spline36);
        let _ = state.handle_hotkey(
            Hotkey::Char {
                ch: 's',
                shift: false,
            },
            0.0,
            false,
        );
        assert_eq!(state.quality.scaler, ScalerKind::Bilinear);
        let _ = state.handle_hotkey(
            Hotkey::Char {
                ch: 's',
                shift: false,
            },
            0.0,
            false,
        );
        assert_eq!(state.quality.scaler, ScalerKind::BicubicCatmullRom);

        let _ = state.handle_hotkey(
            Hotkey::Char {
                ch: 'd',
                shift: false,
            },
            0.0,
            false,
        );
        assert_eq!(state.quality.dither, DitherMode::Triangular);
        let _ = state.handle_hotkey(
            Hotkey::Char {
                ch: 't',
                shift: false,
            },
            0.0,
            false,
        );
        assert_eq!(state.tone_map, ToneMapAlgorithm::Hable);
    }

    #[test]
    fn ab_loop_cycles_and_validates_ordering() {
        let mut state = ControlState::default();
        assert_eq!(
            state.handle_hotkey(
                Hotkey::Char {
                    ch: 'l',
                    shift: false
                },
                2.5,
                false
            ),
            ControlAction::MarkAbPointA(2.5)
        );
        // Setting B <= A fails cleanly and keeps PointA.
        assert_eq!(
            state.handle_hotkey(
                Hotkey::Char {
                    ch: 'l',
                    shift: false
                },
                2.0,
                false
            ),
            ControlAction::None
        );
        assert_eq!(state.ab_loop, AbLoopState::PointA(2.5));

        let act = state.handle_hotkey(
            Hotkey::Char {
                ch: 'l',
                shift: false,
            },
            5.0,
            false,
        );
        assert_eq!(
            act,
            ControlAction::SetAbLoop(AbLoop::new(2.5, 5.0).unwrap())
        );
        assert_eq!(
            state.handle_hotkey(
                Hotkey::Char {
                    ch: 'l',
                    shift: false
                },
                3.0,
                false
            ),
            ControlAction::ClearAbLoop
        );
        assert_eq!(state.ab_loop, AbLoopState::Off);
    }

    #[test]
    fn adjusts_video_eq_audio_delay_eq_preset_and_frame_step() {
        let mut state = ControlState::default();
        let _ = state.handle_hotkey(
            Hotkey::Char {
                ch: '2',
                shift: false,
            },
            0.0,
            false,
        );
        assert!((state.quality.video_eq.brightness - 0.05).abs() < 1e-6);
        let _ = state.handle_hotkey(
            Hotkey::Char {
                ch: '0',
                shift: false,
            },
            0.0,
            false,
        );
        assert!(state.quality.video_eq.is_neutral());

        assert_eq!(
            state.handle_hotkey(
                Hotkey::Char {
                    ch: ']',
                    shift: false
                },
                0.0,
                false
            ),
            ControlAction::ApplyDsp
        );
        assert!((state.audio_delay_ms - 25.0).abs() < 1e-6);
        let _ = state.handle_hotkey(Hotkey::Backspace, 0.0, false);
        assert!((state.audio_delay_ms - 0.0).abs() < 1e-6);

        let _ = state.handle_hotkey(
            Hotkey::Char {
                ch: 'e',
                shift: false,
            },
            0.0,
            false,
        );
        assert_eq!(state.eq_preset, EqPreset::DialogueBoost);
        let dsp = DspControls::new();
        state.apply_dsp(&dsp);
        assert!(!dsp.is_eq_flat());

        assert_eq!(
            state.handle_hotkey(
                Hotkey::Char {
                    ch: '.',
                    shift: false
                },
                1.0,
                true
            ),
            ControlAction::StepForward
        );
        assert_eq!(
            state.handle_hotkey(
                Hotkey::Char {
                    ch: 'a',
                    shift: false
                },
                1.0,
                false
            ),
            ControlAction::CycleAudioTrack
        );
    }
}

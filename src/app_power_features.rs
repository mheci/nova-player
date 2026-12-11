//! Desktop application power-user controller integrating Wave 1–3 engine
//! features into both the Windows (`gpui_app`) and Linux (`gpui_app_linux`)
//! GPUI shells:
//!
//! - MPV-compatible JSON-RPC IPC server (`\\.\pipe\nova-player` on Windows,
//!   owner-only `0600` Unix domain socket on Linux; disabled in tests or when
//!   `NOVA_DISABLE_IPC=1`).
//! - Hot-switchable [`KeymapPreset`] (`Nova` / `MpcHc` / `Vlc` / `Mpv`) chord
//!   resolution and desktop power actions (`Shift+I` HUD, `.` frame-step,
//!   A-B loop, audio delay, EQ presets).
//! - Conditional [`AutoProfileEngine`] evaluation against active media metadata.
//! - Live `Shift+I` performance telemetry HUD formatter combining
//!   `Engine::audio_telemetry()`, `clock_mode()`, `frame_pool_stats()`, A-B
//!   loop, EQ/delay, active auto-profiles, keymap preset, and local IPC status.
//!
//! Strictly obeys `AGENTS.md`: zero unsafe code, platform-neutral, never logs
//! raw remote URLs, magnet links, or credentials.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use nova_app_engine::{DspControls, EQ_BAND_COUNT};
use nova_engine::auto_profiles::{AutoProfileEngine, MediaContext, ProfileEvaluation};
use nova_engine::ipc::{redact_sensitive, IpcCommand, IpcResponse, IpcValue};
use nova_engine::keymap::{KeyModifiers, Keymap, KeymapPreset, PlayerAction};

use crate::engine::Engine;
use crate::ipc_server::{default_endpoint, IpcChannelReceiver, IpcServer};

/// Built-in 10-band audio EQ presets matching `nova-audio`'s
/// `[31, 62, 125, 250, 500, 1k, 2k, 4k, 8k, 16k]` Hz bands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EqPreset {
    #[default]
    Flat,
    Cinema,
    Vocal,
    BassBoost,
    Night,
}

impl EqPreset {
    pub const ALL: &'static [Self] = &[
        Self::Flat,
        Self::Cinema,
        Self::Vocal,
        Self::BassBoost,
        Self::Night,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Flat => "flat",
            Self::Cinema => "cinema",
            Self::Vocal => "vocal",
            Self::BassBoost => "bass-boost",
            Self::Night => "night",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "flat" | "off" | "reset" => Some(Self::Flat),
            "cinema" | "movie" => Some(Self::Cinema),
            "vocal" | "voice" | "dialogue" => Some(Self::Vocal),
            "bass" | "bass-boost" | "bass_boost" => Some(Self::BassBoost),
            "night" | "late-night" | "late_night" => Some(Self::Night),
            _ => None,
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Flat => Self::Cinema,
            Self::Cinema => Self::Vocal,
            Self::Vocal => Self::BassBoost,
            Self::BassBoost => Self::Night,
            Self::Night => Self::Flat,
        }
    }

    pub const fn gains_db(self) -> [f32; EQ_BAND_COUNT] {
        match self {
            Self::Flat => [0.0; EQ_BAND_COUNT],
            Self::Cinema => [2.5, 2.0, 1.0, 0.0, -0.5, 0.5, 1.5, 1.5, 1.0, 0.5],
            Self::Vocal => [-2.0, -1.5, -0.5, 1.5, 3.0, 3.5, 2.5, 1.0, 0.0, -1.0],
            Self::BassBoost => [5.0, 4.5, 3.0, 1.0, 0.0, 0.0, 0.0, 0.5, 0.5, 0.0],
            Self::Night => [-3.5, -2.5, -1.0, 1.5, 2.5, 2.5, 1.5, 0.0, -1.0, -2.0],
        }
    }

    pub fn apply(self, dsp: &DspControls) {
        if self == Self::Flat {
            dsp.reset_eq();
            dsp.set_eq_enabled(false);
        } else {
            dsp.set_eq_enabled(true);
            dsp.set_eq_gains_db(self.gains_db());
        }
    }
}

/// Snapshot of desktop host playback state passed into IPC and HUD formatting.
#[derive(Debug, Clone, Default)]
pub struct PowerHostState {
    pub paused: bool,
    pub volume: f32,
    pub muted: bool,
    pub speed: f32,
    pub position: f64,
    pub duration: f64,
    pub backend: &'static str,
    pub video_size: Option<(u32, u32)>,
    pub media_label: Option<String>,
}

/// Discrete effects emitted by IPC commands or power-user hotkeys for the GPUI
/// shell to apply on its UI thread.
#[derive(Debug, Clone, PartialEq)]
pub enum PowerActionEffect {
    SetPaused(bool),
    TogglePause,
    SeekAbsolute(f64),
    SeekRelative(f64),
    SetVolume(f32),
    SetMuted(bool),
    SetSpeed(f32),
    StepFrameForward,
    ToggleAbLoop,
    ClearAbLoop,
    AudioDelayChanged(f32),
    EqPresetChanged(EqPreset),
    KeymapPresetChanged(KeymapPreset),
    StatsHudToggled(bool),
    Notice(String),
    Quit,
}

/// Shared desktop power-user controller owned by `GpuiPlayer` (Windows) and
/// `LinuxPlayer` (Linux).
pub struct AppPowerController {
    ipc_server: Option<IpcServer>,
    ipc_rx: Option<IpcChannelReceiver>,
    ipc_endpoint: Option<String>,
    keymap: Keymap,
    auto_profiles: AutoProfileEngine,
    last_profile_key: Option<String>,
    last_profile_eval: Option<ProfileEvaluation>,
    show_stats_hud: bool,
    eq_preset: EqPreset,
    audio_delay_ms: f32,
    renderer_label: String,
    scaler_label: String,
    ab_mark_a: Option<f64>,
}

impl Default for AppPowerController {
    fn default() -> Self {
        Self::new()
    }
}

impl AppPowerController {
    /// Construct the controller for the live desktop shell. Automatically
    /// starts the local IPC server unless `NOVA_DISABLE_IPC=1` or running under
    /// `cfg(test)`.
    pub fn new() -> Self {
        let mut controller = Self::new_headless();
        if !ipc_disabled_by_env() {
            let endpoint = default_endpoint();
            match IpcServer::start_with_channel(&endpoint) {
                Ok((server, rx)) => {
                    controller.ipc_endpoint = Some(server.endpoint().to_owned());
                    controller.ipc_server = Some(server);
                    controller.ipc_rx = Some(rx);
                }
                Err(error) => {
                    crate::diag::warn(format_args!(
                        "local IPC server not started on default endpoint: {error}"
                    ));
                }
            }
        }
        controller
    }

    /// Construct without binding an OS IPC endpoint (deterministic for tests).
    pub fn new_headless() -> Self {
        Self {
            ipc_server: None,
            ipc_rx: None,
            ipc_endpoint: None,
            keymap: Keymap::from_preset(KeymapPreset::Nova),
            auto_profiles: AutoProfileEngine::with_builtins(),
            last_profile_key: None,
            last_profile_eval: None,
            show_stats_hud: false,
            eq_preset: EqPreset::Flat,
            audio_delay_ms: 0.0,
            renderer_label: "wgpu-hq".to_owned(),
            scaler_label: "lanczos3".to_owned(),
            ab_mark_a: None,
        }
    }

    /// Construct with an explicit custom IPC pipe/socket endpoint (used by tests
    /// and custom CLI flags).
    pub fn with_ipc_endpoint(endpoint: impl Into<String>) -> io::Result<Self> {
        let mut controller = Self::new_headless();
        let (server, rx) = IpcServer::start_with_channel(endpoint)?;
        controller.ipc_endpoint = Some(server.endpoint().to_owned());
        controller.ipc_server = Some(server);
        controller.ipc_rx = Some(rx);
        Ok(controller)
    }

    pub fn ipc_endpoint(&self) -> Option<&str> {
        self.ipc_endpoint.as_deref()
    }

    pub fn keymap(&self) -> &Keymap {
        &self.keymap
    }

    pub fn keymap_preset(&self) -> KeymapPreset {
        self.keymap.preset()
    }

    pub fn set_keymap_preset(&mut self, preset: KeymapPreset) {
        self.keymap = Keymap::from_preset(preset);
    }

    pub fn cycle_keymap_preset(&mut self) -> KeymapPreset {
        let next = match self.keymap.preset() {
            KeymapPreset::Nova => KeymapPreset::MpcHc,
            KeymapPreset::MpcHc => KeymapPreset::Vlc,
            KeymapPreset::Vlc => KeymapPreset::Mpv,
            KeymapPreset::Mpv => KeymapPreset::Nova,
        };
        self.set_keymap_preset(next);
        next
    }

    /// Resolve a key chord through the active [`KeymapPreset`].
    pub fn resolve_key(
        &self,
        key: &str,
        ctrl: bool,
        alt: bool,
        shift: bool,
    ) -> Option<PlayerAction> {
        self.keymap
            .lookup_key(key, KeyModifiers::new(ctrl, alt, shift))
    }

    pub fn show_stats_hud(&self) -> bool {
        self.show_stats_hud
    }

    pub fn toggle_stats_hud(&mut self) -> bool {
        self.show_stats_hud = !self.show_stats_hud;
        self.show_stats_hud
    }

    pub fn set_stats_hud(&mut self, visible: bool) {
        self.show_stats_hud = visible;
    }

    pub fn eq_preset(&self) -> EqPreset {
        self.eq_preset
    }

    pub fn audio_delay_ms(&self) -> f32 {
        self.audio_delay_ms
    }

    pub fn renderer_label(&self) -> &str {
        &self.renderer_label
    }

    pub fn scaler_label(&self) -> &str {
        &self.scaler_label
    }

    pub fn ab_mark_a(&self) -> Option<f64> {
        self.ab_mark_a
    }

    pub fn last_profile_eval(&self) -> Option<&ProfileEvaluation> {
        self.last_profile_eval.as_ref()
    }

    /// Push current EQ preset and A/V audio delay into the active Rust engine's
    /// lock-free `DspControls`.
    pub fn apply_dsp_to_engine(&self, engine: &Engine) {
        if let Some(dsp) = engine.dsp_controls() {
            self.eq_preset.apply(&dsp);
            dsp.set_delay_ms(self.audio_delay_ms);
        }
    }

    /// Adjust A/V audio delay in milliseconds (`[-2000, +2000]`) and apply to
    /// `Engine::dsp_controls` when available.
    pub fn adjust_audio_delay(&mut self, delta_ms: f32, engine: Option<&Engine>) -> f32 {
        if delta_ms.is_finite() {
            self.audio_delay_ms = (self.audio_delay_ms + delta_ms).clamp(-2000.0, 2000.0);
        }
        if let Some(engine) = engine {
            if let Some(dsp) = engine.dsp_controls() {
                dsp.set_delay_ms(self.audio_delay_ms);
            }
        }
        self.audio_delay_ms
    }

    /// Set absolute A/V audio delay in milliseconds (`[-2000, +2000]`).
    pub fn set_audio_delay_ms(&mut self, delay_ms: f32, engine: Option<&Engine>) -> f32 {
        if delay_ms.is_finite() {
            self.audio_delay_ms = delay_ms.clamp(-2000.0, 2000.0);
        }
        if let Some(engine) = engine {
            if let Some(dsp) = engine.dsp_controls() {
                dsp.set_delay_ms(self.audio_delay_ms);
            }
        }
        self.audio_delay_ms
    }

    pub fn reset_audio_delay(&mut self, engine: Option<&Engine>) {
        self.set_audio_delay_ms(0.0, engine);
    }

    /// Cycle through the 5 built-in 10-band audio EQ presets and apply live.
    pub fn cycle_eq_preset(&mut self, engine: Option<&Engine>) -> EqPreset {
        let next = self.eq_preset.next();
        self.set_eq_preset(next, engine);
        next
    }

    pub fn set_eq_preset(&mut self, preset: EqPreset, engine: Option<&Engine>) {
        self.eq_preset = preset;
        if let Some(engine) = engine {
            if let Some(dsp) = engine.dsp_controls() {
                preset.apply(&dsp);
            }
        }
    }

    /// Perform one step of the interactive A -> A-B -> Clear loop state machine,
    /// applying directly to `Engine::set_ab_loop` / `clear_ab_loop`.
    pub fn step_ab_loop(&mut self, current_pos: f64, engine: Option<&mut Engine>) -> String {
        let pos = if current_pos.is_finite() {
            current_pos.max(0.0)
        } else {
            0.0
        };
        if let Some(engine) = engine {
            if engine.ab_loop().is_some() {
                engine.clear_ab_loop();
                self.ab_mark_a = None;
                return "A-B loop cleared".to_owned();
            }
            if let Some(start) = self.ab_mark_a {
                let (a, b) = if pos > start + 0.05 {
                    (start, pos)
                } else {
                    (pos, start.max(pos + 0.1))
                };
                match engine.set_ab_loop(a, b) {
                    Ok(loop_range) => {
                        self.ab_mark_a = Some(loop_range.start);
                        return format!(
                            "A-B loop active: {:.2}s -> {:.2}s",
                            loop_range.start, loop_range.end
                        );
                    }
                    Err(err) => {
                        self.ab_mark_a = None;
                        return err.message.to_string();
                    }
                }
            }
            self.ab_mark_a = Some(pos);
            return format!("A-B loop start A set at {pos:.2}s");
        }
        self.ab_mark_a = None;
        "No active playback for A-B loop".to_owned()
    }

    pub fn clear_ab_loop(&mut self, engine: Option<&mut Engine>) {
        self.ab_mark_a = None;
        if let Some(engine) = engine {
            engine.clear_ab_loop();
        }
    }

    /// Evaluate auto-profiles for an explicit [`MediaContext`], applying any
    /// matched EQ/renderer/scaler overrides immediately.
    pub fn evaluate_media_context(
        &mut self,
        ctx: &MediaContext,
        engine: Option<&Engine>,
    ) -> &ProfileEvaluation {
        let eval = self.auto_profiles.evaluate(ctx);
        if let Some(renderer) = &eval.overrides.renderer {
            self.renderer_label = renderer.clone();
        }
        if let Some(scaler) = &eval.overrides.scaler {
            self.scaler_label = scaler.clone();
        }
        if let Some(eq_name) = &eval.overrides.eq_preset {
            if let Some(preset) = EqPreset::from_name(eq_name) {
                self.eq_preset = preset;
                if let Some(engine) = engine {
                    if let Some(dsp) = engine.dsp_controls() {
                        preset.apply(&dsp);
                    }
                }
            }
        }
        self.last_profile_eval = Some(eval);
        self.last_profile_eval.as_ref().expect("just assigned")
    }

    /// Lazily evaluate auto-profiles once per opened source using safe metadata
    /// extracted from `Engine` (redacting remote URLs and never logging them).
    pub fn sync_auto_profiles_for_engine(
        &mut self,
        source_key: &str,
        engine: &Engine,
        on_battery: bool,
    ) {
        let cache_key = format!("{source_key}|bat:{on_battery}");
        if self.last_profile_key.as_deref() == Some(cache_key.as_str()) {
            return;
        }
        self.last_profile_key = Some(cache_key);

        let is_network = source_key.starts_with("http://")
            || source_key.starts_with("https://")
            || source_key.starts_with("rtsp://");
        let file_ext = if is_network {
            String::new()
        } else {
            Path::new(source_key)
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase()
        };
        let audio_channels = engine
            .audio_telemetry()
            .map(|t| t.channels.min(u16::from(u8::MAX)) as u8)
            .unwrap_or(2);
        let ctx = MediaContext {
            width: engine.info.width,
            height: engine.info.height,
            fps: if engine.info.fps > 0.0 {
                engine.info.fps
            } else {
                24.0
            },
            is_hdr: false,
            bit_depth: 8,
            codec: String::new(),
            audio_channels,
            file_ext,
            is_network,
            on_battery,
        };
        self.evaluate_media_context(&ctx, Some(engine));
        self.apply_dsp_to_engine(engine);
    }

    /// Clear per-file profile evaluation and A-B mark when closing media.
    pub fn reset_media_state(&mut self) {
        self.last_profile_key = None;
        self.last_profile_eval = None;
        self.ab_mark_a = None;
    }

    /// Drain all pending MPV JSON-RPC IPC commands without blocking, replying
    /// immediately to callers and returning UI effects for the GPUI shell.
    pub fn drain_ipc(
        &mut self,
        host: &PowerHostState,
        mut engine: Option<&mut Engine>,
    ) -> Vec<PowerActionEffect> {
        let mut pending = Vec::new();
        if let Some(rx) = &self.ipc_rx {
            while let Ok(msg) = rx.try_recv() {
                pending.push(msg);
            }
        }
        let mut effects = Vec::new();
        for (req, reply_tx) in pending {
            let (resp, effect) =
                self.handle_ipc_command(req.request_id, req.command, host, engine.as_deref_mut());
            let _ = reply_tx.send(resp);
            if let Some(effect) = effect {
                effects.push(effect);
            }
        }
        effects
    }

    fn handle_ipc_command(
        &mut self,
        request_id: Option<u64>,
        command: IpcCommand,
        host: &PowerHostState,
        engine: Option<&mut Engine>,
    ) -> (IpcResponse, Option<PowerActionEffect>) {
        match command {
            IpcCommand::Play => (
                IpcResponse::ok_empty(request_id),
                Some(PowerActionEffect::SetPaused(false)),
            ),
            IpcCommand::Pause => (
                IpcResponse::ok_empty(request_id),
                Some(PowerActionEffect::SetPaused(true)),
            ),
            IpcCommand::TogglePause => (
                IpcResponse::ok_empty(request_id),
                Some(PowerActionEffect::TogglePause),
            ),
            IpcCommand::Seek { seconds, relative } => {
                if !seconds.is_finite() {
                    return (
                        IpcResponse::err(request_id, "seek target must be finite"),
                        None,
                    );
                }
                let eff = if relative {
                    PowerActionEffect::SeekRelative(seconds)
                } else {
                    PowerActionEffect::SeekAbsolute(seconds.max(0.0))
                };
                (IpcResponse::ok_empty(request_id), Some(eff))
            }
            IpcCommand::FrameStep { backward: false } => {
                if let Some(engine) = engine {
                    match engine.step_frame_forward() {
                        Ok(()) => (
                            IpcResponse::ok_empty(request_id),
                            Some(PowerActionEffect::StepFrameForward),
                        ),
                        Err(err) => (IpcResponse::err(request_id, err.message.as_ref()), None),
                    }
                } else {
                    (
                        IpcResponse::ok_empty(request_id),
                        Some(PowerActionEffect::StepFrameForward),
                    )
                }
            }
            IpcCommand::FrameStep { backward: true } => (
                IpcResponse::err(request_id, "backward frame-step is not supported yet"),
                None,
            ),
            IpcCommand::AbLoop { start, end, clear } => {
                if clear {
                    self.clear_ab_loop(engine);
                    (
                        IpcResponse::ok_empty(request_id),
                        Some(PowerActionEffect::ClearAbLoop),
                    )
                } else if let (Some(a), Some(b)) = (start, end) {
                    if let Some(engine) = engine {
                        match engine.set_ab_loop(a, b) {
                            Ok(_) => {
                                self.ab_mark_a = Some(a);
                                (
                                    IpcResponse::ok_empty(request_id),
                                    Some(PowerActionEffect::Notice(format!(
                                        "A-B loop active: {a:.2}s -> {b:.2}s"
                                    ))),
                                )
                            }
                            Err(err) => (IpcResponse::err(request_id, err.message.as_ref()), None),
                        }
                    } else {
                        (
                            IpcResponse::err(request_id, "no active playback for ab-loop"),
                            None,
                        )
                    }
                } else {
                    let msg = self.step_ab_loop(host.position, engine);
                    (
                        IpcResponse::ok(request_id, IpcValue::String(msg.clone())),
                        Some(PowerActionEffect::Notice(msg)),
                    )
                }
            }
            IpcCommand::CycleRenderer { target } => {
                self.renderer_label =
                    target.unwrap_or_else(|| match self.renderer_label.as_str() {
                        "wgpu-hq" => "wgpu-fast".to_owned(),
                        "wgpu-fast" => "d3d11-native".to_owned(),
                        "d3d11-native" => "software".to_owned(),
                        _ => "wgpu-hq".to_owned(),
                    });
                (
                    IpcResponse::ok(request_id, IpcValue::String(self.renderer_label.clone())),
                    Some(PowerActionEffect::Notice(format!(
                        "Renderer: {}",
                        self.renderer_label
                    ))),
                )
            }
            IpcCommand::CycleScaler { target } => {
                self.scaler_label = target.unwrap_or_else(|| match self.scaler_label.as_str() {
                    "lanczos3" => "spline36".to_owned(),
                    "spline36" => "catmull-rom".to_owned(),
                    "catmull-rom" => "bilinear".to_owned(),
                    _ => "lanczos3".to_owned(),
                });
                (
                    IpcResponse::ok(request_id, IpcValue::String(self.scaler_label.clone())),
                    Some(PowerActionEffect::Notice(format!(
                        "Scaler: {}",
                        self.scaler_label
                    ))),
                )
            }
            IpcCommand::SetEq { parameter, value } => {
                let engine_ref = engine.as_deref();
                if let Some(preset) = EqPreset::from_name(&parameter) {
                    self.set_eq_preset(preset, engine_ref);
                    return (
                        IpcResponse::ok(request_id, IpcValue::String(preset.name().into())),
                        Some(PowerActionEffect::EqPresetChanged(preset)),
                    );
                }
                if parameter.eq_ignore_ascii_case("preamp") {
                    if let Some(dsp) = engine_ref.and_then(Engine::dsp_controls) {
                        dsp.set_preamp_db(value as f32);
                    }
                    return (IpcResponse::ok_empty(request_id), None);
                }
                if let Ok(band) = parameter.parse::<usize>() {
                    if band < EQ_BAND_COUNT {
                        if let Some(dsp) = engine_ref.and_then(Engine::dsp_controls) {
                            dsp.set_eq_enabled(true);
                            dsp.set_eq_band_gain_db(band, value as f32);
                        }
                        return (IpcResponse::ok_empty(request_id), None);
                    }
                }
                (
                    IpcResponse::err(request_id, format!("unknown EQ parameter: {parameter}")),
                    None,
                )
            }
            IpcCommand::SetAudioDelay { seconds } => {
                let ms = self.set_audio_delay_ms((seconds * 1000.0) as f32, engine.as_deref());
                (
                    IpcResponse::ok(request_id, IpcValue::Float(f64::from(ms) / 1000.0)),
                    Some(PowerActionEffect::AudioDelayChanged(ms)),
                )
            }
            IpcCommand::GetProperty { name } => {
                let engine_ref = engine.as_deref();
                let value = match name.as_str() {
                    "pause" => Some(IpcValue::Bool(host.paused)),
                    "volume" => Some(IpcValue::Float(f64::from(host.volume * 100.0))),
                    "mute" => Some(IpcValue::Bool(host.muted)),
                    "speed" => Some(IpcValue::Float(f64::from(host.speed))),
                    "time-pos" => Some(IpcValue::Float(host.position)),
                    "duration" => Some(IpcValue::Float(host.duration)),
                    "audio-delay" => Some(IpcValue::Float(f64::from(self.audio_delay_ms) / 1000.0)),
                    "eq-preset" => Some(IpcValue::String(self.eq_preset.name().to_owned())),
                    "keymap-preset" => {
                        Some(IpcValue::String(self.keymap.preset().name().to_owned()))
                    }
                    "renderer" => Some(IpcValue::String(self.renderer_label.clone())),
                    "scaler" => Some(IpcValue::String(self.scaler_label.clone())),
                    "stats-hud" => Some(IpcValue::Bool(self.show_stats_hud)),
                    "clock-mode" => engine_ref
                        .and_then(Engine::clock_mode)
                        .map(|m| IpcValue::String(format!("{m:?}"))),
                    _ => None,
                };
                match value {
                    Some(val) => (IpcResponse::ok(request_id, val), None),
                    None => (
                        IpcResponse::err(request_id, format!("unknown property: {name}")),
                        None,
                    ),
                }
            }
            IpcCommand::SetProperty { name, value } => match (name.as_str(), value) {
                ("pause", IpcValue::Bool(paused)) => (
                    IpcResponse::ok_empty(request_id),
                    Some(PowerActionEffect::SetPaused(paused)),
                ),
                ("mute", IpcValue::Bool(muted)) => (
                    IpcResponse::ok_empty(request_id),
                    Some(PowerActionEffect::SetMuted(muted)),
                ),
                ("volume", val) if val.as_f64().is_some() => {
                    let pct = val.as_f64().unwrap_or(100.0).clamp(0.0, 200.0);
                    (
                        IpcResponse::ok_empty(request_id),
                        Some(PowerActionEffect::SetVolume((pct / 100.0) as f32)),
                    )
                }
                ("speed", val) if val.as_f64().is_some() => {
                    let speed = val.as_f64().unwrap_or(1.0).clamp(0.05, 16.0) as f32;
                    (
                        IpcResponse::ok_empty(request_id),
                        Some(PowerActionEffect::SetSpeed(speed)),
                    )
                }
                ("audio-delay", val) if val.as_f64().is_some() => {
                    let ms = self.set_audio_delay_ms(
                        (val.as_f64().unwrap_or(0.0) * 1000.0) as f32,
                        engine.as_deref(),
                    );
                    (
                        IpcResponse::ok_empty(request_id),
                        Some(PowerActionEffect::AudioDelayChanged(ms)),
                    )
                }
                ("eq-preset", IpcValue::String(name)) => match EqPreset::from_name(&name) {
                    Some(preset) => {
                        self.set_eq_preset(preset, engine.as_deref());
                        (
                            IpcResponse::ok_empty(request_id),
                            Some(PowerActionEffect::EqPresetChanged(preset)),
                        )
                    }
                    None => (
                        IpcResponse::err(request_id, format!("unknown eq-preset: {name}")),
                        None,
                    ),
                },
                ("keymap-preset", IpcValue::String(name)) => match KeymapPreset::from_name(&name) {
                    Some(preset) => {
                        self.set_keymap_preset(preset);
                        (
                            IpcResponse::ok_empty(request_id),
                            Some(PowerActionEffect::KeymapPresetChanged(preset)),
                        )
                    }
                    None => (
                        IpcResponse::err(request_id, format!("unknown keymap-preset: {name}")),
                        None,
                    ),
                },
                ("stats-hud", IpcValue::Bool(visible)) => {
                    self.set_stats_hud(visible);
                    (
                        IpcResponse::ok_empty(request_id),
                        Some(PowerActionEffect::StatsHudToggled(visible)),
                    )
                }
                _ => (
                    IpcResponse::err(request_id, format!("unsupported property update: {name}")),
                    None,
                ),
            },
            IpcCommand::GetStats => {
                let stats = self.stats_value(host, engine.as_deref());
                (IpcResponse::ok(request_id, stats), None)
            }
            IpcCommand::Quit { .. } => (
                IpcResponse::ok_empty(request_id),
                Some(PowerActionEffect::Quit),
            ),
            IpcCommand::Screenshot { .. } => (
                IpcResponse::ok_empty(request_id),
                Some(PowerActionEffect::Notice(
                    "Screenshot requested via IPC".to_owned(),
                )),
            ),
            IpcCommand::LoadFile { target, .. } => {
                let safe = redact_sensitive(&target);
                (
                    IpcResponse::err(
                        request_id,
                        format!("loadfile over IPC requires interactive open ({safe})"),
                    ),
                    None,
                )
            }
        }
    }

    fn stats_value(&self, host: &PowerHostState, engine: Option<&Engine>) -> IpcValue {
        let mut map = BTreeMap::new();
        map.insert("paused".into(), IpcValue::Bool(host.paused));
        map.insert("position".into(), IpcValue::Float(host.position));
        map.insert("duration".into(), IpcValue::Float(host.duration));
        map.insert("speed".into(), IpcValue::Float(f64::from(host.speed)));
        map.insert("backend".into(), IpcValue::String(host.backend.to_owned()));
        map.insert(
            "renderer".into(),
            IpcValue::String(self.renderer_label.clone()),
        );
        map.insert("scaler".into(), IpcValue::String(self.scaler_label.clone()));
        map.insert(
            "eq_preset".into(),
            IpcValue::String(self.eq_preset.name().to_owned()),
        );
        map.insert(
            "audio_delay_ms".into(),
            IpcValue::Float(f64::from(self.audio_delay_ms)),
        );
        map.insert(
            "keymap_preset".into(),
            IpcValue::String(self.keymap.preset().name().to_owned()),
        );
        if let Some(eval) = &self.last_profile_eval {
            map.insert(
                "profiles".into(),
                IpcValue::Array(
                    eval.matched_profiles
                        .iter()
                        .cloned()
                        .map(IpcValue::String)
                        .collect(),
                ),
            );
        }
        if let Some(engine) = engine {
            if let Some(clock) = engine.clock_mode() {
                map.insert("clock_mode".into(), IpcValue::String(format!("{clock:?}")));
            }
            if let Some(audio) = engine.audio_telemetry() {
                map.insert("audio_backend".into(), IpcValue::String(audio.backend_name));
                map.insert(
                    "audio_sample_rate".into(),
                    IpcValue::Int(i64::from(audio.sample_rate)),
                );
                map.insert(
                    "audio_channels".into(),
                    IpcValue::Int(i64::from(audio.channels)),
                );
                map.insert(
                    "audio_underruns".into(),
                    IpcValue::Int(audio.underrun_count as i64),
                );
            }
            if let Some(ab) = engine.ab_loop() {
                map.insert("ab_start".into(), IpcValue::Float(ab.start));
                map.insert("ab_end".into(), IpcValue::Float(ab.end));
            }
        }
        IpcValue::Object(map)
    }

    /// Format compact multi-line telemetry for the `Shift+I` HUD overlay.
    /// Remote URLs, magnets, and credentials are always redacted.
    pub fn format_telemetry_hud(
        &self,
        host: &PowerHostState,
        engine: Option<&Engine>,
    ) -> Vec<String> {
        let mut lines = Vec::with_capacity(8);
        let state_label = if host.paused { "PAUSED" } else { "PLAYING" };
        let res = host
            .video_size
            .map(|(w, h)| format!("{w}x{h}"))
            .unwrap_or_else(|| "no-video".to_owned());
        lines.push(format!(
            "Nova Telemetry [{state_label}] | Backend: {} | Video: {res} | {:.2}x",
            if host.backend.is_empty() {
                "idle"
            } else {
                host.backend
            },
            host.speed
        ));
        if let Some(label) = &host.media_label {
            lines.push(format!("Media: {}", redact_sensitive(label)));
        }
        lines.push(format!(
            "Time: {:.2}s / {:.2}s | Renderer: {} | Scaler: {}",
            host.position, host.duration, self.renderer_label, self.scaler_label
        ));

        if let Some(engine) = engine {
            let clock = engine
                .clock_mode()
                .map(|m| format!("{m:?}"))
                .unwrap_or_else(|| "Wall".to_owned());
            let pool = engine
                .frame_pool_stats()
                .map(|p| {
                    format!(
                        "alloc={} recycle={} avail={}/{}",
                        p.allocations, p.recycles, p.available, p.limit
                    )
                })
                .unwrap_or_else(|| "n/a".to_owned());
            lines.push(format!("Clock: {clock} | Frame Pool: {pool}"));

            if let Some(audio) = engine.audio_telemetry() {
                lines.push(format!(
                    "Audio: {} {}Hz {}ch ({}) | lat={:.1}ms | underrun={} overrun={} | DSP={}",
                    audio.backend_name,
                    audio.sample_rate,
                    audio.channels,
                    audio.sample_format,
                    audio.buffer_latency_ms,
                    audio.underrun_count,
                    audio.overrun_count,
                    if audio.dsp_bypassed {
                        "bypass"
                    } else {
                        "active"
                    }
                ));
            }
            if let Some(ab) = engine.ab_loop() {
                lines.push(format!("A-B Loop: {:.2}s -> {:.2}s", ab.start, ab.end));
            } else if let Some(a) = self.ab_mark_a {
                lines.push(format!("A-B Loop: A={a:.2}s (waiting for B)"));
            }
        } else if let Some(a) = self.ab_mark_a {
            lines.push(format!("A-B Loop: A={a:.2}s (waiting for B)"));
        }

        let profiles = self
            .last_profile_eval
            .as_ref()
            .filter(|e| !e.matched_profiles.is_empty())
            .map(|e| e.matched_profiles.join(", "))
            .unwrap_or_else(|| "none".to_owned());
        lines.push(format!(
            "EQ: {} | A/V Delay: {:+.0} ms | Profiles: {profiles}",
            self.eq_preset.name(),
            self.audio_delay_ms
        ));

        let ipc_status = self
            .ipc_endpoint
            .as_deref()
            .map(|ep| format!("active ({ep})"))
            .unwrap_or_else(|| "disabled".to_owned());
        lines.push(format!(
            "Keymap: {} | IPC: {ipc_status}",
            self.keymap.preset().name()
        ));
        lines
    }
}

fn ipc_disabled_by_env() -> bool {
    cfg!(test) || std::env::var("NOVA_DISABLE_IPC").as_deref() == Ok("1")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc_server::IpcClient;
    use nova_engine::ipc::IpcRequest;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEST_PIPE_SEQ: AtomicU64 = AtomicU64::new(1);

    fn unique_endpoint() -> String {
        let id = format!(
            "power-{}-{}-{}",
            std::process::id(),
            TEST_PIPE_SEQ.fetch_add(1, Ordering::Relaxed),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        #[cfg(windows)]
        {
            format!(r"\\.\pipe\nova-player-test-{id}")
        }
        #[cfg(not(windows))]
        {
            std::env::temp_dir()
                .join(format!("nova-player-test-{id}.sock"))
                .to_string_lossy()
                .into_owned()
        }
    }

    #[test]
    fn keymap_preset_switching_and_eq_delay_state_work() {
        let mut ctrl = AppPowerController::new_headless();
        assert_eq!(ctrl.keymap_preset(), KeymapPreset::Nova);
        assert_eq!(
            ctrl.resolve_key("I", false, false, true),
            Some(PlayerAction::ToggleStatsHud)
        );
        assert_eq!(ctrl.cycle_keymap_preset(), KeymapPreset::MpcHc);
        assert_eq!(
            ctrl.resolve_key("J", true, false, false),
            Some(PlayerAction::ToggleStatsHud)
        );
        assert_eq!(ctrl.cycle_keymap_preset(), KeymapPreset::Vlc);
        assert_eq!(
            ctrl.resolve_key("E", false, false, false),
            Some(PlayerAction::FrameStepForward)
        );
        assert_eq!(ctrl.cycle_keymap_preset(), KeymapPreset::Mpv);
        assert_eq!(ctrl.cycle_keymap_preset(), KeymapPreset::Nova);

        assert_eq!(ctrl.cycle_eq_preset(None), EqPreset::Cinema);
        assert_eq!(ctrl.adjust_audio_delay(50.0, None), 50.0);
        assert_eq!(ctrl.adjust_audio_delay(-125.0, None), -75.0);
        ctrl.reset_audio_delay(None);
        assert_eq!(ctrl.audio_delay_ms(), 0.0);
    }

    #[test]
    fn auto_profile_evaluation_and_telemetry_hud_redact_sensitive_urls() {
        let mut ctrl = AppPowerController::new_headless();
        let ctx = MediaContext {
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
        };
        let eval = ctrl.evaluate_media_context(&ctx, None);
        assert!(eval.matched_profiles.contains(&"hdr-cinema".to_owned()));
        assert!(eval
            .matched_profiles
            .contains(&"surround-downmix".to_owned()));
        assert_eq!(ctrl.renderer_label(), "wgpu-hdr");
        assert_eq!(ctrl.eq_preset(), EqPreset::Cinema);

        let host = PowerHostState {
            paused: false,
            volume: 0.8,
            muted: false,
            speed: 1.0,
            position: 42.5,
            duration: 120.0,
            backend: "Rust",
            video_size: Some((3840, 2160)),
            media_label: Some(
                "https://alice:topsecret@stream.example.com/movie.m3u8?token=xyz".into(),
            ),
        };
        let hud = ctrl.format_telemetry_hud(&host, None).join("\n");
        assert!(hud.contains("wgpu-hdr"));
        assert!(hud.contains("cinema"));
        assert!(hud.contains("[REDACTED_URL]"));
        assert!(!hud.contains("topsecret"));
        assert!(!hud.contains("stream.example.com"));
    }

    #[test]
    fn ipc_server_integration_dispatches_commands_and_returns_effects() {
        let endpoint = unique_endpoint();
        let mut ctrl = AppPowerController::with_ipc_endpoint(&endpoint).expect("start IPC");
        let host = PowerHostState {
            paused: false,
            volume: 0.75,
            muted: false,
            speed: 1.25,
            position: 10.0,
            duration: 90.0,
            backend: "Rust",
            video_size: Some((1920, 1080)),
            media_label: None,
        };

        let client_ep = endpoint.clone();
        let client_thread = std::thread::spawn(move || {
            let mut client = IpcClient::connect(&client_ep).expect("connect");
            let r1 = client
                .send_request(&IpcRequest::new(
                    IpcCommand::SetAudioDelay { seconds: 0.15 },
                    Some(1),
                ))
                .expect("set-audio-delay");
            let r2 = client
                .send_request(&IpcRequest::new(
                    IpcCommand::SetEq {
                        parameter: "vocal".into(),
                        value: 0.0,
                    },
                    Some(2),
                ))
                .expect("set-eq");
            let r3 = client
                .send_request(&IpcRequest::new(IpcCommand::GetStats, Some(3)))
                .expect("get-stats");
            (r1, r2, r3)
        });

        let mut effects = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while effects.len() < 2 && std::time::Instant::now() < deadline {
            effects.extend(ctrl.drain_ipc(&host, None));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Drain one more time for GetStats (no UI effect, just IPC reply).
        for _ in 0..20 {
            effects.extend(ctrl.drain_ipc(&host, None));
            if client_thread.is_finished() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let (r1, r2, r3) = client_thread.join().expect("client join");
        assert!(r1.is_ok());
        assert!(r2.is_ok());
        assert!(r3.is_ok());
        assert_eq!(ctrl.audio_delay_ms(), 150.0);
        assert_eq!(ctrl.eq_preset(), EqPreset::Vocal);
        assert!(effects.contains(&PowerActionEffect::AudioDelayChanged(150.0)));
        assert!(effects.contains(&PowerActionEffect::EqPresetChanged(EqPreset::Vocal)));
    }
}

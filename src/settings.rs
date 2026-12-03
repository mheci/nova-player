//! Settings model.
//!
//! Two layers:
//!  * Nova-native options (applied to the Rust engine directly), and
//!  * a complete table of every documented mpv backend option (generated from mpv's
//!    own manual, `mpv_options.rs`): all editable, searchable, persisted.
//!
//! The Rust engine applies the subset it implements (see `apply_to_engine`);
//! every value is stored and round-tripped regardless. `mpv` keys unknown to the
//! engine are kept verbatim.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::audio_device::{self, AudioDeviceInfo, OutputDescriptor};
use crate::audio_eq::AudioEq;
use crate::audio_processing::AudioProcessing;
use crate::command_palette::RECENT_LIMIT;
use crate::display::SmoothMotion;
use crate::engine::Engine;
use crate::keymap::{Action, Binding, Keymap};
use crate::mouse_controls::MouseConfig;
use crate::mpv_scripts::ScriptConfig;
use crate::playback_limits::PlaybackLimits;
use crate::proxy_config::ProxyConfig;
use crate::subtitle_position::SubtitlePosition;
use crate::subtitle_style::SubtitleStyle;
use crate::video_color::VideoColor;
use crate::ytdlp::{Quality, YtdlpConfig};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum BackendKind {
    /// Use mpv when installed, otherwise the native FFmpeg engine.
    #[default]
    Auto,
    Native,
    Mpv,
}

/// Schema version written by this build. Files without the field parse as 0
/// and are upgraded by [`crate::settings_migration`] before the next save.
pub const SCHEMA_VERSION: u32 = 1;

/// mpv options seeded for new and existing settings files: the high-quality
/// profile, sharpest practical scalers, motion interpolation, resampling and
/// debanding. The native FFmpeg backend ignores them; explicit user values win.
pub const QUALITY_MPV_DEFAULTS: &[(&str, &str)] = &[
    ("profile", "high-quality"),
    ("scale", "ewa_lanczossharp"),
    ("cscale", "ewa_lanczossoft"),
    ("dscale", "mitchell"),
    ("tscale", "oversample"),
    ("interpolation", "yes"),
    ("video-sync", "display-resample"),
    ("correct-downscaling", "yes"),
    ("linear-downscaling", "yes"),
    ("sigmoid-upscaling", "yes"),
    ("deband", "yes"),
    ("dither-depth", "auto"),
];

fn quality_mpv_options() -> BTreeMap<String, String> {
    QUALITY_MPV_DEFAULTS
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn default_ui_text_scale() -> f32 {
    1.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Version of the persisted shape; absent in legacy files (0).
    #[serde(default)]
    pub schema_version: u32,
    /// Unknown and legacy keys, retained verbatim across load and save.
    #[serde(flatten)]
    pub extras: BTreeMap<String, Value>,
    // ---- backend
    pub backend: BackendKind,
    /// Explicit mpv.exe path; empty = auto-detect.
    pub mpv_path: String,
    /// Explicit yt-dlp.exe path; empty = auto-detect.
    pub ytdlp_path: String,
    /// Browser identifier for `--cookies-from-browser`; empty = off.
    pub ytdlp_cookies_from_browser: String,
    /// Preselected height for the next URL prompt; never skips the prompt.
    pub last_stream_height: Option<u32>,
    // ---- Nova-native
    pub volume: f32, // 0..1 (mpv `volume` is 0..100; we store 0..1 here)
    pub muted: bool,
    pub speed: f32,
    pub hwdec: bool,
    /// Native motion smoothing target; mpv uses its own `interpolation` option.
    pub smooth_motion: SmoothMotion,
    pub loop_file: bool,
    pub always_on_top: bool,
    pub preferred_audio_language: String,
    /// Stable, sanitized id of the chosen output device. `None` = system
    /// default. Only ids are stored: never names, paths or secrets.
    #[serde(default)]
    pub audio_device_id: Option<String>,
    pub preferred_subtitle_language: String,
    pub remember_position: bool,
    pub resume_positions: BTreeMap<String, f64>, // per-file resume points (seconds)
    pub resume_speeds: BTreeMap<String, f32>,    // per-file playback speed
    /// Last local playlist/session, as file or URL strings.
    pub last_playlist: Vec<String>,
    pub last_playlist_index: usize,
    // ---- UI-free media models; persisted here and mapped to mpv before launch
    #[serde(default)]
    pub audio_eq: AudioEq,
    #[serde(default)]
    pub video_color: VideoColor,
    #[serde(default)]
    pub audio_processing: AudioProcessing,
    #[serde(default)]
    pub subtitle_position: SubtitlePosition,
    #[serde(default)]
    pub subtitle_style: SubtitleStyle,
    #[serde(default)]
    pub playback_limits: PlaybackLimits,
    /// Credential key references only; never a password or token.
    #[serde(default)]
    pub proxy: ProxyConfig,
    #[serde(default)]
    pub player_mouse: MouseConfig,
    pub window_transparent: bool,
    pub mica: bool,
    pub osc_autohide_secs: f32,
    pub subtitles: bool,
    pub subtitle_scale: f32,
    #[serde(default = "default_ui_text_scale")]
    pub ui_text_scale: f32,
    pub screenshot_dir: Option<PathBuf>,
    // ---- library
    pub library_enabled: bool,
    /// Configured library roots. Every folder in this list is enabled.
    pub library_folders: Vec<PathBuf>,
    // ---- complete mpv option surface; key = mpv option name without `--`, value = raw string
    pub mpv: BTreeMap<String, String>,
    /// User-selected Lua scripts and script-opts. Loaded by the mpv backend only.
    pub scripts: ScriptConfig,
    /// Forward keys Nova did not consume to mpv scripts. Off by default: script
    /// bindings can collide with Nova's own shortcuts.
    pub forward_unmatched_keys: bool,
    /// Persisted update-notification state (ignored versions, snooze, backoff).
    pub update_notifications: crate::update_notification::PersistedUpdateState,
    /// User keybinding overrides: action name -> chord strings. Only actions
    /// listed here replace their defaults; everything else stays default.
    #[serde(default)]
    pub keyboard_overrides: BTreeMap<String, Vec<String>>,
    /// Most recently executed palette command ids, newest first.
    #[serde(default)]
    pub recent_commands: Vec<String>,
    /// Most recently opened palette files, newest first.
    #[serde(default)]
    pub recent_files: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            schema_version: SCHEMA_VERSION,
            extras: BTreeMap::new(),
            backend: BackendKind::Auto,
            mpv_path: String::new(),
            ytdlp_path: String::new(),
            ytdlp_cookies_from_browser: String::new(),
            last_stream_height: None,
            volume: 1.0,
            muted: false,
            speed: 1.0,
            hwdec: true,
            smooth_motion: SmoothMotion::Fps60,
            loop_file: false,
            always_on_top: false,
            preferred_audio_language: String::new(),
            audio_device_id: None,
            preferred_subtitle_language: String::new(),
            remember_position: true,
            resume_positions: BTreeMap::new(),
            resume_speeds: BTreeMap::new(),
            last_playlist: Vec::new(),
            last_playlist_index: 0,
            audio_eq: AudioEq::default(),
            video_color: VideoColor::default(),
            audio_processing: AudioProcessing::default(),
            subtitle_position: SubtitlePosition::default(),
            subtitle_style: SubtitleStyle::default(),
            playback_limits: PlaybackLimits::default(),
            proxy: ProxyConfig::default(),
            player_mouse: MouseConfig::default(),
            window_transparent: true,
            mica: true,
            osc_autohide_secs: 2.5,
            subtitles: true,
            subtitle_scale: 1.0,
            ui_text_scale: 1.0,
            screenshot_dir: None,
            library_enabled: true,
            library_folders: Vec::new(),
            mpv: quality_mpv_options(),
            scripts: ScriptConfig::default(),
            forward_unmatched_keys: false,
            update_notifications: crate::update_notification::PersistedUpdateState::default(),
            keyboard_overrides: BTreeMap::new(),
            recent_commands: Vec::new(),
            recent_files: Vec::new(),
        }
    }
}

/// Outcome of resolving the persisted device choice against a device list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceResolution<'a> {
    /// Selected output, or `None` when the list is empty (system default).
    pub device: Option<&'a AudioDeviceInfo>,
    /// Set when a saved id was present but no longer matches any device.
    /// Callers should surface it; resolution itself still falls back.
    pub warning: Option<String>,
}

impl Settings {
    /// Trusted config handed to yt-dlp helpers. Quality is only a prompt default.
    pub fn ytdlp_config(&self) -> YtdlpConfig {
        let browser = self.ytdlp_cookies_from_browser.trim();
        YtdlpConfig {
            enabled: true,
            path: self.ytdlp_path.clone(),
            quality: Quality::Best,
            cookies_from_browser: if browser.is_empty() {
                None
            } else {
                Some(browser.to_owned())
            },
            extra_args: Vec::new(),
        }
    }

    /// Resolve the saved overrides into a keymap. Invalid entries are dropped
    /// when settings are loaded; a defensive fallback covers direct mutation.
    pub fn keymap(&self) -> Keymap {
        match Keymap::from_map(&self.keyboard_overrides) {
            Ok(keymap) => keymap,
            Err(error) => {
                crate::diag::warn(format_args!(
                    "could not apply saved keyboard overrides: {error}; using defaults"
                ));
                Keymap::new()
            }
        }
    }

    /// Reduce a keymap to the actions that differ from the defaults, for storage
    /// in [`Self::keyboard_overrides`].
    pub fn export_keyboard_overrides(keymap: &Keymap) -> BTreeMap<String, Vec<String>> {
        let defaults = Keymap::new().to_map();
        keymap
            .to_map()
            .into_iter()
            .filter(|(name, chords)| defaults.get(name) != Some(chords))
            .collect()
    }

    /// Remember one palette command id (newest first, deduped and bounded).
    pub fn push_recent_command(&mut self, id: impl Into<String>) {
        push_recent(&mut self.recent_commands, id);
    }

    /// Remember one palette file (newest first, deduped and bounded).
    pub fn push_recent_file(&mut self, path: impl Into<String>) {
        push_recent(&mut self.recent_files, path);
    }

    pub fn path() -> PathBuf {
        crate::app_dirs::app_config_dir().join("settings.json")
    }

    pub fn load() -> Self {
        Self::load_from(&Self::path())
    }

    /// Save settings, reporting failures only through diagnostics.
    pub fn save(&self) {
        if let Err(e) = self.try_save() {
            crate::diag::error(format_args!("could not save settings: {e}"));
        }
    }

    /// Same as `save`, but surfaces failures to callers that can show them.
    pub fn try_save(&self) -> Result<(), String> {
        self.ytdlp_config().validate()?;
        self.save_to(&Self::path())
    }

    fn sanitize(&mut self) {
        self.sanitize_audio_device();
        self.sanitize_media_models();
        self.sanitize_keyboard_overrides();
        self.sanitize_recents();
        self.resume_positions
            .retain(|key, _| !crate::probe::classify_source(Path::new(key)).is_remote());
        self.resume_speeds = std::mem::take(&mut self.resume_speeds)
            .into_iter()
            .map(|(key, speed)| (crate::probe::source_key(Path::new(&key)), speed))
            .collect();
        let current = self.last_playlist_index;
        let mut saved = Vec::new();
        let mut saved_index = 0;
        for (index, source) in std::mem::take(&mut self.last_playlist)
            .into_iter()
            .enumerate()
        {
            if let Some(source) = crate::probe::session_source(Path::new(&source)) {
                if index == current {
                    saved_index = saved.len();
                }
                saved.push(source);
            }
        }
        self.last_playlist = saved;
        self.last_playlist_index = saved_index;
    }

    /// Each media model owns its bounds. An invalid saved object is replaced
    /// wholesale so no half-valid configuration reaches mpv or disk.
    fn sanitize_media_models(&mut self) {
        let result = self.audio_eq.validate();
        reset_if_invalid(&mut self.audio_eq, "audio_eq", result, AudioEq::default());
        let result = self.video_color.validate();
        reset_if_invalid(
            &mut self.video_color,
            "video_color",
            result,
            VideoColor::default(),
        );
        let result = self.audio_processing.validate();
        reset_if_invalid(
            &mut self.audio_processing,
            "audio_processing",
            result,
            AudioProcessing::default(),
        );
        let result = self.subtitle_position.validate();
        reset_if_invalid(
            &mut self.subtitle_position,
            "subtitle_position",
            result,
            SubtitlePosition::default(),
        );
        let result = self.subtitle_style.validate();
        reset_if_invalid(
            &mut self.subtitle_style,
            "subtitle_style",
            result,
            SubtitleStyle::default(),
        );
        let result = self.playback_limits.validate();
        reset_if_invalid(
            &mut self.playback_limits,
            "playback_limits",
            result,
            PlaybackLimits::default(),
        );
        // Proxy stores a credential-store key reference, never a password.
        let result = self.proxy.validate();
        reset_if_invalid(&mut self.proxy, "proxy", result, ProxyConfig::default());
        let result = self.player_mouse.validate();
        reset_if_invalid(
            &mut self.player_mouse,
            "player_mouse",
            result,
            MouseConfig::default(),
        );
    }

    /// Trim and validate the saved id; empty or unsafe values clear the choice.
    fn sanitize_audio_device(&mut self) {
        let Some(raw) = self.audio_device_id.take() else {
            return;
        };
        if raw.trim().is_empty() {
            return;
        }
        match audio_device::sanitize_device_id(&raw) {
            Some(id) => self.audio_device_id = Some(id),
            None => crate::diag::warn("ignoring an invalid saved audio device id"),
        }
    }

    /// Keep only valid, canonical chords; unknown actions and bad chords are
    /// ignored with a warning so one stale entry cannot break the whole map.
    fn sanitize_keyboard_overrides(&mut self) {
        let saved = std::mem::take(&mut self.keyboard_overrides);
        for (name, chords) in saved {
            let Some(action) = Action::from_name(&name) else {
                crate::diag::warn(format_args!("ignoring unknown keyboard action: {name}"));
                continue;
            };
            let mut seen = BTreeSet::new();
            let mut valid = Vec::new();
            for chord in chords {
                match Binding::parse(action, &chord) {
                    Ok(binding) => {
                        let canonical = binding.format();
                        if seen.insert(canonical.clone()) {
                            valid.push(canonical);
                        } else {
                            crate::diag::warn(format_args!(
                                "ignoring duplicate chord {chord} for {name}"
                            ));
                        }
                    }
                    Err(error) => crate::diag::warn(format_args!(
                        "ignoring invalid chord {chord} for {name}: {error}"
                    )),
                }
            }
            if !valid.is_empty() {
                self.keyboard_overrides.insert(name, valid);
            }
        }
    }

    /// Recents are newest-first, deduped, bounded and free of source secrets.
    fn sanitize_recents(&mut self) {
        self.recent_commands = std::mem::take(&mut self.recent_commands)
            .into_iter()
            .filter_map(safe_recent_command)
            .collect();
        self.recent_commands = dedupe_bounded(std::mem::take(&mut self.recent_commands));
        self.recent_files = std::mem::take(&mut self.recent_files)
            .into_iter()
            .filter_map(|path| crate::probe::session_source(Path::new(&path)))
            .collect();
        self.recent_files = dedupe_bounded(std::mem::take(&mut self.recent_files));
        self.ui_text_scale = if self.ui_text_scale.is_finite() {
            self.ui_text_scale.clamp(0.9, 1.3)
        } else {
            1.0
        };
    }

    fn load_from(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<Self>(&text) {
                Ok(mut settings) => {
                    settings.sanitize();
                    for (name, value) in QUALITY_MPV_DEFAULTS {
                        settings
                            .mpv
                            .entry((*name).to_owned())
                            .or_insert_with(|| (*value).to_owned());
                    }
                    settings
                }
                Err(e) => {
                    match backup_corrupt(path) {
                        Ok(backup) => crate::diag::error(format_args!(
                            "invalid settings JSON at {} ({e}); preserved as {}",
                            path.display(),
                            backup.display()
                        )),
                        Err(be) => crate::diag::error(format_args!(
                            "invalid settings JSON at {} ({e}); could not back it up: {be}",
                            path.display()
                        )),
                    }
                    Self::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                crate::diag::error(format_args!(
                    "could not open settings at {}: {e}; using defaults",
                    path.display()
                ));
                Self::default()
            }
        }
    }

    /// Write a sibling temp file, flush it, then rename it into place: readers
    /// never see a half-written settings.json and a crash cannot truncate it.
    fn save_to(&self, path: &Path) -> Result<(), String> {
        let mut sanitized = self.clone();
        sanitized.sanitize();
        let json = serde_json::to_string_pretty(&sanitized)
            .map_err(|e| format!("serialize settings: {e}"))?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create settings directory {}: {e}", parent.display()))?;
        }
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(format!(
            ".tmp-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let tmp = path.with_file_name(name);

        let result = (|| -> Result<(), String> {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)
                .map_err(|e| format!("open temp file {}: {e}", tmp.display()))?;
            file.write_all(json.as_bytes())
                .map_err(|e| format!("write temp file: {e}"))?;
            file.sync_all()
                .map_err(|e| format!("flush temp file: {e}"))?;
            drop(file);
            fs::rename(&tmp, path).map_err(|e| format!("replace {}: {e}", path.display()))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    /// Resolve the saved id, falling back to the system default and then the
    /// most preferred device. A stale id reports a warning instead of failing.
    pub fn resolve_audio_device<'a>(
        &self,
        devices: &'a [AudioDeviceInfo],
    ) -> AudioDeviceResolution<'a> {
        let saved = self.audio_device_id.as_deref();
        let device = audio_device::select_device(devices, saved);
        let warning = saved
            .filter(|id| !id.is_empty() && !devices.iter().any(|d| d.id.as_str() == *id))
            .map(|id| {
                format!(
                    "saved audio device '{id}' is no longer available; using the system default"
                )
            });
        AudioDeviceResolution { device, warning }
    }

    /// Persist a device id after trimming/validation. Invalid or empty input
    /// clears the choice (`None` = system default); returns true when saved.
    pub fn set_audio_device(&mut self, id: &str) -> bool {
        self.audio_device_id = audio_device::sanitize_device_id(id);
        self.audio_device_id.is_some()
    }

    /// Map an engine-facing output choice to mpv's `audio-device` option. mpv
    /// exposes both the option (`--audio-device=<id>` at launch) and the
    /// `audio-device` property, so no custom launch argument is needed. A
    /// system-default choice emits nothing. The native engine ignores this:
    /// rodio opens only the default sink, and playback there is unchanged.
    pub fn mpv_audio_device_option(descriptor: &OutputDescriptor) -> Option<(String, String)> {
        descriptor
            .device_id
            .as_ref()
            .map(|id| ("audio-device".to_owned(), id.clone()))
    }

    /// Merge persisted media models into `mpv` before launching. A model at its
    /// default is a no-op, so existing saved options are never overwritten by
    /// untouched fields. Playback limits need the source, so that caller owns
    /// `PlaybackLimits::mpv_options`.
    pub fn apply_media_to_mpv(&mut self) {
        if self.audio_eq != AudioEq::default() {
            self.audio_eq.apply_to_mpv(&mut self.mpv);
        }
        if self.video_color != VideoColor::default() {
            self.video_color.apply_to_mpv(&mut self.mpv);
        }
        if self.audio_processing != AudioProcessing::default() {
            self.audio_processing.apply_to_mpv(&mut self.mpv);
        }
        if self.subtitle_style != SubtitleStyle::default() {
            self.subtitle_style.apply_to_mpv(&mut self.mpv);
        }
        if self.subtitle_position != SubtitlePosition::default() {
            self.subtitle_position
                .apply_to_mpv(&mut self.mpv, &self.subtitle_style);
        }
        for (name, value) in self.proxy.launch().mpv {
            self.mpv.insert(name, value);
        }
    }

    /// Apply everything the Rust engine supports. `mpv.*` keys without an engine
    /// mapping are retained in `self.mpv` untouched.
    pub fn apply_to_engine(&self, e: &mut Engine) {
        // Native mappings: hwdec (auto/no), loop-file/loop, aid, vid/audio,
        // vf/af (FFmpeg filter syntax), and Nova's volume/mute/speed controls.
        // Not applied: preferred languages, subtitle track/rendering, window/VO/GPU
        // options, and every other mpv key. Those remain available to the mpv backend.
        e.hwdec = match self.mpv_get("hwdec") {
            Some(v) => !matches!(v.to_ascii_lowercase().as_str(), "no" | "false" | "0"),
            None => self.hwdec,
        };
        e.loop_file = self
            .mpv_loop("loop-file")
            .or_else(|| self.mpv_loop("loop"))
            .unwrap_or(self.loop_file);
        e.smooth_motion = self.smooth_motion;
        e.video_enabled = !self.video_disabled();
        e.audio_enabled = !self.audio_disabled();
        // audio track selection: `aid` = auto | no | <absolute FFmpeg stream index>
        e.audio_track = match self.mpv_get("aid") {
            Some(v) if v.eq_ignore_ascii_case("no") => Some(u32::MAX), // disabled handled by caller
            Some(v) if v.eq_ignore_ascii_case("auto") => None,
            Some(v) => v.parse::<u32>().ok(),
            None => None,
        };
        // Preserve FFmpeg's escaping/grouping verbatim instead of splitting on commas.
        e.video_filters = self
            .mpv_get("vf")
            .map(|v| vec![v.to_owned()])
            .unwrap_or_default();
        e.audio_filters = self
            .mpv_get("af")
            .map(|v| vec![v.to_owned()])
            .unwrap_or_default();
        // set_speed also respawns once so hwdec/track/filter changes reach FFmpeg.
        e.set_speed(self.speed);
        e.set_volume(self.volume);
        e.set_muted(self.muted);
    }

    fn mpv_get(&self, name: &str) -> Option<&str> {
        self.mpv
            .get(name)
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn mpv_bool(&self, name: &str) -> Option<bool> {
        self.mpv_get(name)
            .and_then(|v| match v.to_ascii_lowercase().as_str() {
                "yes" | "true" | "1" | "on" => Some(true),
                "no" | "false" | "0" | "off" => Some(false),
                _ => None,
            })
    }

    fn mpv_loop(&self, name: &str) -> Option<bool> {
        self.mpv_get(name)
            .and_then(|v| match v.to_ascii_lowercase().as_str() {
                "inf" | "yes" | "true" | "on" => Some(true),
                "no" | "false" | "off" => Some(false),
                _ => v.parse::<i64>().ok().map(|count| count > 0),
            })
    }

    pub fn audio_disabled(&self) -> bool {
        self.mpv_get("aid")
            .is_some_and(|v| v.eq_ignore_ascii_case("no"))
            || self.mpv_bool("audio") == Some(false)
    }

    pub fn video_disabled(&self) -> bool {
        self.mpv_get("vid")
            .is_some_and(|v| v.eq_ignore_ascii_case("no"))
            || self.mpv_bool("video") == Some(false)
    }
}

fn push_recent(list: &mut Vec<String>, value: impl Into<String>) {
    let value = value.into();
    list.retain(|old| old != &value);
    list.insert(0, value);
    list.truncate(RECENT_LIMIT);
}

fn dedupe_bounded(values: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    values
        .into_iter()
        .filter(|value| seen.insert(value.clone()))
        .take(RECENT_LIMIT)
        .collect()
}

fn reset_if_invalid<T, E: std::fmt::Display>(
    field: &mut T,
    name: &str,
    result: Result<(), E>,
    default: T,
) {
    if let Err(error) = result {
        crate::diag::warn(format_args!(
            "invalid saved {name}: {error}; using defaults"
        ));
        *field = default;
    }
}

/// Palette ids for files embed a path; drop credentialed URLs there too.
fn safe_recent_command(id: String) -> Option<String> {
    for prefix in ["recent:", "library:"] {
        if let Some(path) = id.strip_prefix(prefix) {
            return crate::probe::session_source(Path::new(path))
                .map(|safe| format!("{prefix}{safe}"));
        }
    }
    Some(id)
}

/// Keep unreadable JSON for the user instead of silently replacing it.
fn backup_corrupt(path: &Path) -> Result<PathBuf, String> {
    let mut name = path.as_os_str().to_os_string();
    name.push(".bad");
    let first = path.with_file_name(name);
    let backup = if first.exists() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let mut name = path.as_os_str().to_os_string();
        name.push(format!(".bad-{stamp}"));
        path.with_file_name(name)
    } else {
        first
    };
    fs::copy(path, &backup)
        .map_err(|e| format!("copy {} to {}: {e}", path.display(), backup.display()))?;
    Ok(backup)
}

#[cfg(test)]
mod tests {
    use super::{Settings, QUALITY_MPV_DEFAULTS};
    use crate::audio_device::{self, AudioDeviceInfo, AudioDeviceKind, OutputDescriptor};
    use crate::audio_eq::{AudioEq, EqPreset};
    use crate::audio_processing::{AudioProcessing, Preset as AudioPreset};
    use crate::command_palette::RECENT_LIMIT;
    use crate::display::SmoothMotion;
    use crate::keymap::{Action, Modifiers};
    use crate::mouse_controls::MouseConfig;
    use crate::playback_limits::{PlaybackLimits, Preset as LimitsPreset};
    use crate::proxy_config::{ProxyConfig, ProxyMode};
    use crate::subtitle_position::{AlignmentPreset, PositionIntent, SubtitlePosition};
    use crate::subtitle_style::SubtitleStyle;
    use crate::update_notification::{NotificationPolicy, PersistedUpdateState, UpdateNotifier};
    use crate::video_color::{ColorPreset, VideoColor};
    use serde_json::json;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nova-settings-test-{}-{label}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn smooth_motion_defaults_on_and_round_trips() {
        let defaults = Settings::default();
        assert_eq!(defaults.smooth_motion, SmoothMotion::Fps60);

        let dir = temp_dir("smooth-motion");
        let path = dir.join("settings.json");
        fs::write(&path, r#"{"schema_version":1}"#).unwrap();
        assert_eq!(
            Settings::load_from(&path).smooth_motion,
            SmoothMotion::Fps60,
            "legacy files pick up the default"
        );

        let mut changed = defaults.clone();
        changed.smooth_motion = SmoothMotion::Off;
        changed.save_to(&path).unwrap();
        assert_eq!(Settings::load_from(&path).smooth_motion, SmoothMotion::Off);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn quality_defaults_seed_new_and_loaded_settings_without_overriding_choices() {
        let defaults = Settings::default();
        for (name, value) in QUALITY_MPV_DEFAULTS {
            assert_eq!(defaults.mpv.get(*name).map(String::as_str), Some(*value));
        }
        let dir = temp_dir("quality-defaults");
        let path = dir.join("settings.json");
        fs::write(&path, r#"{"schema_version":1,"mpv":{"scale":"bilinear"}}"#).unwrap();
        let loaded = Settings::load_from(&path);
        assert_eq!(
            loaded.mpv.get("scale").map(String::as_str),
            Some("bilinear")
        );
        assert_eq!(
            loaded.mpv.get("interpolation").map(String::as_str),
            Some("yes")
        );
        assert_eq!(
            loaded.mpv.get("profile").map(String::as_str),
            Some("high-quality")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    fn device(id: &str, name: &str, is_default: bool, kind: AudioDeviceKind) -> AudioDeviceInfo {
        AudioDeviceInfo {
            id: id.into(),
            name: name.into(),
            is_default,
            kind,
            channels: None,
            sample_rates: Vec::new(),
        }
    }

    #[test]
    fn ui_text_scale_clamps_to_supported_range() {
        let mut settings = Settings {
            ui_text_scale: 2.0,
            ..Settings::default()
        };
        settings.sanitize();
        assert_eq!(settings.ui_text_scale, 1.3);

        settings.ui_text_scale = 0.1;
        settings.sanitize();
        assert_eq!(settings.ui_text_scale, 0.9);

        settings.ui_text_scale = f32::NAN;
        settings.sanitize();
        assert_eq!(settings.ui_text_scale, 1.0);
    }

    #[test]
    fn session_and_speed_fields_round_trip_and_old_configs_default() {
        let mut settings = Settings {
            last_playlist: vec!["a.mp4".into(), "magnet:?xt=urn:btih:abc".into()],
            last_playlist_index: 1,
            ..Settings::default()
        };
        settings.resume_speeds.insert("a.mp4".into(), 1.5);
        settings.library_folders = vec![PathBuf::from(r"C:\Media")];
        let back: Settings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(back.last_playlist, settings.last_playlist);
        assert_eq!(back.last_playlist_index, 1);
        assert_eq!(back.resume_speeds, settings.resume_speeds);
        assert_eq!(back.library_folders, settings.library_folders);

        let old: Settings = serde_json::from_str("{}").unwrap();
        assert!(old.last_playlist.is_empty());
        assert_eq!(old.last_playlist_index, 0);
        assert!(old.resume_speeds.is_empty());
        assert!(old.library_enabled);
        assert!(old.library_folders.is_empty());
    }

    #[test]
    fn ytdlp_fields_round_trip_and_validate() {
        let mut settings = Settings {
            ytdlp_path: "C:\\tools\\yt-dlp.exe".into(),
            ytdlp_cookies_from_browser: "firefox".into(),
            last_stream_height: Some(720),
            ..Settings::default()
        };
        let json = serde_json::to_string(&settings).unwrap();
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(back.ytdlp_path, settings.ytdlp_path);
        assert_eq!(back.ytdlp_cookies_from_browser, "firefox");
        assert_eq!(back.last_stream_height, Some(720));
        let config = back.ytdlp_config();
        assert_eq!(config.path, settings.ytdlp_path);
        assert_eq!(config.cookies_from_browser.as_deref(), Some("firefox"));
        config.validate().unwrap();

        settings.ytdlp_cookies_from_browser = "Firefox profile".into();
        assert!(settings.ytdlp_config().validate().is_err());
        settings.ytdlp_cookies_from_browser.clear();
        assert_eq!(settings.ytdlp_config().cookies_from_browser, None);
    }

    #[test]
    fn mpv_boolean_parser_does_not_misread_auto_or_unknown_values() {
        let mut settings = Settings::default();
        settings.mpv.insert("audio".into(), "auto".into());
        settings.mpv.insert("video".into(), "maybe".into());
        assert_eq!(settings.mpv_bool("audio"), None);
        assert_eq!(settings.mpv_bool("video"), None);
        assert!(!settings.audio_disabled());
        assert!(!settings.video_disabled());

        settings.mpv.insert("audio".into(), " NO ".into());
        settings.mpv.insert("video".into(), "off".into());
        assert!(settings.audio_disabled());
        assert!(settings.video_disabled());
    }

    #[test]
    fn mpv_loop_accepts_infinite_and_positive_counts() {
        let mut settings = Settings::default();
        for value in ["inf", "yes", "3"] {
            settings.mpv.insert("loop-file".into(), value.into());
            assert_eq!(settings.mpv_loop("loop-file"), Some(true));
        }
        for value in ["no", "0", "-1"] {
            settings.mpv.insert("loop-file".into(), value.into());
            assert_eq!(settings.mpv_loop("loop-file"), Some(false));
        }
        settings.mpv.insert("loop-file".into(), "auto".into());
        assert_eq!(settings.mpv_loop("loop-file"), None);
    }

    #[test]
    fn atomic_save_round_trips_resume_positions_and_leaves_no_temp_files() {
        let dir = temp_dir("save");
        let path = dir.join("settings.json");
        let mut settings = Settings {
            volume: 0.42,
            ..Settings::default()
        };
        settings
            .resume_positions
            .insert("C:\\videos\\a.mkv".into(), 123.5);
        settings.save_to(&path).unwrap();

        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.volume, 0.42);
        assert_eq!(
            loaded.resume_positions.get("C:\\videos\\a.mkv"),
            Some(&123.5)
        );
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");

        settings.volume = 0.7;
        settings.save_to(&path).unwrap();
        assert_eq!(Settings::load_from(&path).volume, 0.7);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn secret_urls_are_removed_or_redacted_when_settings_load_and_save() {
        let dir = temp_dir("source-redaction");
        let path = dir.join("settings.json");
        let mut settings = Settings {
            last_playlist: vec![
                "local.mp4".into(),
                "https://alice:top-secret@example.test/private.mp4?token=secret".into(),
                "https://example.test/public.mp4".into(),
            ],
            last_playlist_index: 1,
            ..Settings::default()
        };
        settings.resume_positions.insert("local.mp4".into(), 12.0);
        settings.resume_positions.insert(
            "https://alice:top-secret@example.test/private.mp4?token=secret".into(),
            42.0,
        );
        settings.resume_speeds.insert(
            "https://alice:top-secret@example.test/private.mp4?token=secret".into(),
            1.5,
        );

        fs::write(&path, serde_json::to_string(&settings).unwrap()).unwrap();
        let loaded = Settings::load_from(&path);
        assert_eq!(
            loaded.last_playlist,
            ["local.mp4", "https://example.test/public.mp4"]
        );
        assert_eq!(loaded.last_playlist_index, 0);
        assert_eq!(loaded.resume_positions.len(), 1);
        assert_eq!(loaded.resume_positions.get("local.mp4"), Some(&12.0));
        assert_eq!(
            loaded
                .resume_speeds
                .get("https://example.test/…?<redacted>"),
            Some(&1.5)
        );

        settings.save_to(&path).unwrap();
        let json = fs::read_to_string(&path).unwrap();
        for secret in ["alice", "top-secret", "private.mp4", "token=secret"] {
            assert!(!json.contains(secret), "settings leaked {secret}");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn lua_script_settings_round_trip_and_default_to_off() {
        let defaults = Settings::default();
        assert!(!defaults.forward_unmatched_keys);
        assert!(defaults.scripts.files.is_empty());

        let mut settings = Settings {
            forward_unmatched_keys: true,
            ..Settings::default()
        };
        settings
            .scripts
            .files
            .push(PathBuf::from(r"C:\Scripts\a.lua"));
        settings
            .scripts
            .disabled_scripts
            .insert(PathBuf::from(r"C:\Scripts\b.lua"));
        settings
            .scripts
            .script_options
            .push(crate::mpv_scripts::ScriptOption {
                key: "a-label".into(),
                value: "x,y".into(),
            });
        let dir = temp_dir("lua");
        let path = dir.join("settings.json");
        settings.save_to(&path).unwrap();
        let loaded = Settings::load_from(&path);
        assert_eq!(
            loaded.forward_unmatched_keys,
            settings.forward_unmatched_keys
        );
        assert_eq!(loaded.scripts, settings.scripts);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn settings_without_script_fields_load_as_empty_and_off() {
        let dir = temp_dir("legacy");
        let path = dir.join("settings.json");
        fs::write(&path, r#"{"volume":0.5}"#).unwrap();
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.volume, 0.5);
        assert!(!loaded.forward_unmatched_keys);
        assert!(loaded.scripts.files.is_empty());
        assert!(loaded.scripts.script_options.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn corrupt_settings_are_backed_up_and_defaults_used() {
        let dir = temp_dir("corrupt");
        let path = dir.join("settings.json");
        let bad = "{ this is not json";
        fs::write(&path, bad).unwrap();

        let loaded = Settings::load_from(&path);
        assert!(loaded.resume_positions.is_empty());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            bad,
            "corrupt file must not be destroyed"
        );
        assert_eq!(
            fs::read_to_string(dir.join("settings.json.bad")).unwrap(),
            bad
        );

        Settings::load_from(&path);
        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names
                .iter()
                .any(|name| name.starts_with("settings.json.bad-")),
            "{names:?}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn new_fields_default_when_absent_from_old_json() {
        let old: Settings = serde_json::from_str(r#"{"volume":0.5}"#).unwrap();
        assert_eq!(old.volume, 0.5);
        assert!(old.keyboard_overrides.is_empty());
        assert!(old.recent_commands.is_empty());
        assert!(old.recent_files.is_empty());
        assert_eq!(old.update_notifications, PersistedUpdateState::default());

        let dir = temp_dir("legacy-new-fields");
        let path = dir.join("settings.json");
        fs::write(&path, r#"{"volume":0.5}"#).unwrap();
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.volume, 0.5);
        assert!(loaded.keyboard_overrides.is_empty());
        assert!(loaded.recent_commands.is_empty());
        assert!(loaded.recent_files.is_empty());
        assert_eq!(loaded.update_notifications, PersistedUpdateState::default());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn keyboard_overrides_resolve_to_keymap_and_export_only_changes() {
        let mut settings = Settings::default();
        settings
            .keyboard_overrides
            .insert("screenshot".into(), vec!["F12".into(), "Ctrl+F12".into()]);
        settings
            .keyboard_overrides
            .insert("quit".into(), vec!["Ctrl+Q".into()]);
        let keymap = settings.keymap();
        assert_eq!(
            keymap.action_for("F12", Modifiers::NONE),
            Some(Action::Screenshot)
        );
        assert_eq!(
            keymap.action_for("Q", Modifiers::ctrl()),
            Some(Action::Quit)
        );
        assert_eq!(
            keymap.action_for("Space", Modifiers::NONE),
            Some(Action::PlayPause),
            "untouched actions keep their defaults"
        );
        assert!(keymap.conflicts().is_empty());

        let exported = Settings::export_keyboard_overrides(&keymap);
        assert_eq!(exported, settings.keyboard_overrides);
        assert!(!exported.contains_key("play_pause"));

        let dir = temp_dir("keyboard-overrides");
        let path = dir.join("settings.json");
        settings.save_to(&path).unwrap();
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.keyboard_overrides, settings.keyboard_overrides);
        assert_eq!(loaded.keymap().to_map(), keymap.to_map());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn malformed_unknown_and_duplicate_overrides_are_ignored_on_load() {
        let dir = temp_dir("bad-overrides");
        let path = dir.join("settings.json");
        fs::write(
            &path,
            r#"{"keyboard_overrides":{
                "unknown_action":["Q"],
                "quit":["Ctrl+Q","Ctrl+Q","Ctrl","Meta+Q"],
                "screenshot":["shift+F12","Shift+F12","Ctrl"]
            }}"#,
        )
        .unwrap();
        let loaded = Settings::load_from(&path);
        assert!(!loaded.keyboard_overrides.contains_key("unknown_action"));
        assert_eq!(
            loaded.keyboard_overrides.get("quit"),
            Some(&vec!["Ctrl+Q".to_owned()])
        );
        assert_eq!(
            loaded.keyboard_overrides.get("screenshot"),
            Some(&vec!["Shift+F12".to_owned()])
        );
        let keymap = loaded.keymap();
        assert_eq!(
            keymap.action_for("Q", Modifiers::ctrl()),
            Some(Action::Quit)
        );
        assert_eq!(
            keymap.action_for("F12", Modifiers::shift()),
            Some(Action::Screenshot)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recents_are_bounded_deduped_and_redacted_on_load_and_save() {
        let secret = "https://alice:top-secret@example.test/private.mp4?token=secret";
        let mut commands: Vec<String> = (0..RECENT_LIMIT + 5)
            .map(|index| format!("action:{index}"))
            .collect();
        commands.push("action:0".into());
        commands.push(format!("recent:{secret}"));
        let settings = Settings {
            recent_commands: commands,
            recent_files: vec![
                "C:\\videos\\a.mkv".into(),
                "C:\\videos\\a.mkv".into(),
                secret.into(),
                "https://example.test/public.mp4".into(),
            ],
            ..Settings::default()
        };

        let dir = temp_dir("recents");
        let path = dir.join("settings.json");
        settings.save_to(&path).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        for needle in ["alice", "top-secret", "private.mp4", "token=secret"] {
            assert!(!saved.contains(needle), "settings leaked {needle}");
        }

        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.recent_commands.len(), RECENT_LIMIT);
        assert_eq!(loaded.recent_commands[0], "action:0");
        let unique: std::collections::BTreeSet<&str> =
            loaded.recent_commands.iter().map(String::as_str).collect();
        assert_eq!(unique.len(), RECENT_LIMIT);
        assert_eq!(
            loaded.recent_files,
            ["C:\\videos\\a.mkv", "https://example.test/public.mp4"]
        );

        let mut pushed = Settings::default();
        for index in 0..RECENT_LIMIT + 3 {
            pushed.push_recent_command(format!("action:{index}"));
        }
        pushed.push_recent_command("action:0");
        assert_eq!(pushed.recent_commands.len(), RECENT_LIMIT);
        assert_eq!(pushed.recent_commands[0], "action:0");
        pushed.push_recent_file("C:\\videos\\b.mkv");
        pushed.push_recent_file("C:\\videos\\b.mkv");
        assert_eq!(pushed.recent_files, ["C:\\videos\\b.mkv"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn update_notification_snapshot_round_trips_and_defaults_when_absent() {
        let persisted = PersistedUpdateState {
            ignored_versions: vec!["v0.4.0".into()],
            last_check_unix_secs: Some(1_700_000_000),
            snooze_until_unix_secs: Some(1_700_000_600),
            snoozed_version: Some("0.4.0".into()),
            consecutive_failures: 3,
        };
        let notifier =
            UpdateNotifier::with_persisted(NotificationPolicy::default(), persisted.clone());
        assert_eq!(notifier.snapshot(), persisted);

        let settings = Settings {
            update_notifications: persisted.clone(),
            ..Settings::default()
        };
        let back: Settings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(back.update_notifications, persisted);

        let partial: Settings = serde_json::from_str(r#"{"update_notifications":{}}"#).unwrap();
        assert_eq!(
            partial.update_notifications,
            PersistedUpdateState::default()
        );
    }

    #[test]
    fn audio_device_id_round_trips_and_defaults_to_system_default() {
        assert_eq!(Settings::default().audio_device_id, None);
        let old: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(old.audio_device_id, None);

        let settings = Settings {
            audio_device_id: Some("headphones".into()),
            ..Settings::default()
        };
        let dir = temp_dir("audio-device-roundtrip");
        let path = dir.join("settings.json");
        settings.save_to(&path).unwrap();
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.audio_device_id.as_deref(), Some("headphones"));
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["audio_device_id"], "headphones");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn set_audio_device_trims_validates_and_clears() {
        let mut settings = Settings::default();
        assert!(settings.set_audio_device("  Speakers-2  "));
        assert_eq!(settings.audio_device_id.as_deref(), Some("speakers-2"));
        assert!(settings.set_audio_device("headphones"));
        assert_eq!(settings.audio_device_id.as_deref(), Some("headphones"));
        for bad in ["", "   ", "a b", "https://alice:secret@example.test"] {
            assert!(!settings.set_audio_device(bad), "{bad:?}");
            assert_eq!(settings.audio_device_id, None, "{bad:?}");
        }
    }

    #[test]
    fn missing_saved_device_falls_back_and_reports_a_warning() {
        let devices = vec![
            device("speakers", "Speakers", false, AudioDeviceKind::Speakers),
            device(
                "headphones",
                "Headphones",
                true,
                AudioDeviceKind::Headphones,
            ),
        ];
        let stale = Settings {
            audio_device_id: Some("usb".into()),
            ..Settings::default()
        };
        let resolved = stale.resolve_audio_device(&devices);
        assert_eq!(resolved.device.map(|d| d.id.as_str()), Some("headphones"));
        assert!(resolved
            .warning
            .as_deref()
            .is_some_and(|warning| warning.contains("usb")));

        let saved = Settings {
            audio_device_id: Some("speakers".into()),
            ..Settings::default()
        };
        let resolved = saved.resolve_audio_device(&devices);
        assert_eq!(resolved.device.map(|d| d.id.as_str()), Some("speakers"));
        assert_eq!(resolved.warning, None);

        let empty: Vec<AudioDeviceInfo> = Vec::new();
        let resolved = stale.resolve_audio_device(&empty);
        assert_eq!(resolved.device, None);
        assert!(resolved.warning.is_some());
    }

    #[test]
    fn changed_default_follows_the_fallback_when_saved_device_is_gone() {
        let settings = Settings {
            audio_device_id: Some("gone".into()),
            ..Settings::default()
        };
        let before = vec![
            device("a", "Speakers", true, AudioDeviceKind::Speakers),
            device("b", "Headphones", false, AudioDeviceKind::Headphones),
        ];
        assert_eq!(
            settings.resolve_audio_device(&before).device.unwrap().id,
            "a"
        );
        let after = vec![
            device("a", "Speakers", false, AudioDeviceKind::Speakers),
            device("b", "Headphones", true, AudioDeviceKind::Headphones),
        ];
        assert_eq!(
            settings.resolve_audio_device(&after).device.unwrap().id,
            "b"
        );
    }

    #[test]
    fn invalid_and_blank_audio_device_ids_are_cleared_on_load() {
        let dir = temp_dir("bad-audio-device");
        let path = dir.join("settings.json");
        for raw in [
            "",
            "   ",
            "bad id",
            "a/b",
            "https://alice:secret@example.test/?token=secret",
            "a\u{202e}b",
        ] {
            let json = format!(
                "{{\"audio_device_id\":{}}}",
                serde_json::to_string(raw).unwrap()
            );
            fs::write(&path, json).unwrap();
            let loaded = Settings::load_from(&path);
            assert_eq!(loaded.audio_device_id, None, "{raw:?}");
        }
        fs::write(&path, r#"{"audio_device_id":null}"#).unwrap();
        assert_eq!(Settings::load_from(&path).audio_device_id, None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn audio_device_id_never_serializes_secrets() {
        let settings = Settings {
            audio_device_id: Some("https://alice:top-secret@example.test/?token=secret".into()),
            ..Settings::default()
        };
        let dir = temp_dir("audio-device-secrets");
        let path = dir.join("settings.json");
        settings.save_to(&path).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        for needle in ["alice", "top-secret", "example.test", "token=secret"] {
            assert!(!saved.contains(needle), "settings leaked {needle}");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mpv_audio_device_option_maps_descriptor_to_launch_arg() {
        let descriptor = OutputDescriptor {
            device_id: Some("usb-headset".into()),
            name: "USB Headset".into(),
            sample_rate: Some(48_000),
            channels: Some(2),
        };
        let (name, value) = Settings::mpv_audio_device_option(&descriptor).unwrap();
        assert_eq!(name, "audio-device");
        assert_eq!(value, "usb-headset");
        assert_eq!(format!("--{name}={value}"), "--audio-device=usb-headset");

        let devices = vec![device(
            "speakers",
            "Speakers",
            true,
            AudioDeviceKind::Speakers,
        )];
        let chosen = audio_device::output_descriptor(&devices, Some("speakers"));
        assert_eq!(
            Settings::mpv_audio_device_option(&chosen),
            Some(("audio-device".into(), "speakers".into()))
        );

        let system_default = OutputDescriptor {
            device_id: None,
            ..descriptor
        };
        assert_eq!(Settings::mpv_audio_device_option(&system_default), None);
    }

    #[test]
    fn media_models_default_when_absent_from_old_json() {
        let old: Settings = serde_json::from_str(r#"{"volume":0.5}"#).unwrap();
        assert_eq!(old.volume, 0.5);
        assert_eq!(old.audio_eq, AudioEq::default());
        assert_eq!(old.video_color, VideoColor::default());
        assert_eq!(old.audio_processing, AudioProcessing::default());
        assert_eq!(old.subtitle_position, SubtitlePosition::default());
        assert_eq!(old.subtitle_style, SubtitleStyle::default());
        assert_eq!(old.playback_limits, PlaybackLimits::default());
        assert_eq!(old.proxy, ProxyConfig::default());
        assert_eq!(old.player_mouse, MouseConfig::default());

        // A partial object still means the model's documented default.
        let partial: Settings =
            serde_json::from_str(r#"{"audio_eq":{},"audio_processing":{}}"#).unwrap();
        assert_eq!(partial.audio_eq, AudioEq::default());
        assert_eq!(partial.audio_processing, AudioProcessing::default());

        let dir = temp_dir("legacy-media-models");
        let path = dir.join("settings.json");
        fs::write(&path, r#"{"volume":0.5}"#).unwrap();
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.volume, 0.5);
        assert_eq!(loaded.audio_eq, AudioEq::default());
        assert_eq!(loaded.proxy, ProxyConfig::default());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn media_models_round_trip_through_atomic_save_and_load() {
        let mouse = MouseConfig {
            double_click_ms: 250,
            click_delay_ms: 300,
            ..MouseConfig::default()
        };
        let settings = Settings {
            audio_eq: AudioEq::preset(EqPreset::Rock),
            video_color: VideoColor::preset(ColorPreset::Cinema),
            audio_processing: AudioProcessing::preset(AudioPreset::Night),
            subtitle_position: SubtitlePosition::default()
                .apply(PositionIntent::SetPosition(50.0))
                .apply(PositionIntent::SetPreset(AlignmentPreset::Top)),
            playback_limits: PlaybackLimits::preset(LimitsPreset::DataSaver),
            proxy: ProxyConfig {
                mode: ProxyMode::Manual,
                http: Some("http://proxy.example:8080".into()),
                credential_key: Some("main".into()),
                ..ProxyConfig::default()
            },
            player_mouse: mouse,
            ..Settings::default()
        };
        let dir = temp_dir("media-roundtrip");
        let path = dir.join("settings.json");
        settings.save_to(&path).unwrap();
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.audio_eq, settings.audio_eq);
        assert_eq!(loaded.video_color, settings.video_color);
        assert_eq!(loaded.audio_processing, settings.audio_processing);
        assert_eq!(loaded.subtitle_position, settings.subtitle_position);
        assert_eq!(loaded.subtitle_style, settings.subtitle_style);
        assert_eq!(loaded.playback_limits, settings.playback_limits);
        assert_eq!(loaded.proxy, settings.proxy);
        assert_eq!(loaded.player_mouse, settings.player_mouse);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invalid_media_models_are_reset_to_defaults_on_load_and_save() {
        let dir = temp_dir("bad-media-models");
        let path = dir.join("settings.json");
        fs::write(
            &path,
            json!({
                "volume": 0.5,
                "audio_eq": {"gains_db": [999.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]},
                "video_color": {"brightness": 500.0},
                "audio_processing": {"boost_db": 99.0},
                "subtitle_position": {"position": 200.0, "font_scale": 1.0},
                "subtitle_style": {"font_family": "sans-serif", "font_size": -1.0},
                "playback_limits": {"max_height": 1},
                "proxy": {"mode": "manual", "credential_key": "bad key"}
            })
            .to_string(),
        )
        .unwrap();
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.volume, 0.5, "unrelated settings survive");
        assert_eq!(loaded.audio_eq, AudioEq::default());
        assert_eq!(loaded.video_color, VideoColor::default());
        assert_eq!(loaded.audio_processing, AudioProcessing::default());
        assert_eq!(loaded.subtitle_position, SubtitlePosition::default());
        assert_eq!(loaded.subtitle_style, SubtitleStyle::default());
        assert_eq!(loaded.playback_limits, PlaybackLimits::default());
        assert_eq!(loaded.proxy, ProxyConfig::default());

        let settings = Settings {
            audio_eq: AudioEq {
                gains_db: [999.0; 10],
                ..AudioEq::default()
            },
            ..Settings::default()
        };
        settings.save_to(&path).unwrap();
        assert_eq!(Settings::load_from(&path).audio_eq, AudioEq::default());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn media_models_apply_to_mpv_only_when_non_default() {
        let mut settings = Settings::default();
        settings.mpv.insert("volume".into(), "50".into());
        settings.mpv.insert("af".into(), "stale".into());
        let before = settings.mpv.clone();
        settings.apply_media_to_mpv();
        assert_eq!(settings.mpv, before, "defaults leave saved options alone");

        settings.audio_eq = AudioEq::preset(EqPreset::Rock);
        settings.video_color = VideoColor::preset(ColorPreset::Cinema);
        settings.audio_processing = AudioProcessing::preset(AudioPreset::Night);
        settings.subtitle_style.font_family = "Consolas".into();
        settings.subtitle_style.bold = true;
        settings.subtitle_position =
            SubtitlePosition::default().apply(PositionIntent::SetPosition(50.0));
        settings.proxy = ProxyConfig {
            mode: ProxyMode::Manual,
            http: Some("http://proxy.example:8080".into()),
            ..ProxyConfig::default()
        };
        settings.apply_media_to_mpv();
        assert!(
            settings.mpv["af"].starts_with("equalizer=f=31:"),
            "{:?}",
            settings.mpv["af"]
        );
        assert_eq!(settings.mpv["brightness"], "-2.0");
        assert_eq!(settings.mpv["replaygain"], "track");
        assert_eq!(settings.mpv["sub-font"], "Consolas");
        assert_eq!(settings.mpv["sub-pos"], "50");
        assert_eq!(settings.mpv["http-proxy"], "http://proxy.example:8080");
        assert_eq!(settings.mpv["volume"], "50", "unrelated options survive");
    }

    #[test]
    fn proxy_serializes_only_a_credential_key_reference() {
        let settings = Settings {
            proxy: ProxyConfig {
                mode: ProxyMode::Manual,
                http: Some("http://proxy.example:8080".into()),
                credential_key: Some("main".into()),
                ..ProxyConfig::default()
            },
            ..Settings::default()
        };
        let json = serde_json::to_string(&settings).unwrap();
        assert!(json.contains("\"credential_key\":\"main\""));
        for field in [
            "credential_secret",
            "credential_password",
            "password",
            "secret",
        ] {
            assert!(!json.contains(field), "settings serialized {field}");
        }
        let debug = format!("{:?}", settings.proxy);
        assert!(!debug.contains("main"), "proxy Debug echoed the key name");
    }
}

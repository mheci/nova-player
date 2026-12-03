//! Settings model.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::audio_device::{self, AudioDeviceInfo};
use crate::audio_eq::AudioEq;
use crate::audio_processing::AudioProcessing;
use crate::command_palette::RECENT_LIMIT;
use crate::display::SmoothMotion;
use crate::engine::Engine;
use crate::keymap::{Action, Binding, Keymap};
use crate::mouse_controls::MouseConfig;
use crate::playback_limits::PlaybackLimits;
use crate::proxy_config::ProxyConfig;
use crate::subtitle_position::SubtitlePosition;
use crate::subtitle_style::SubtitleStyle;
use crate::video_color::VideoColor;
use crate::ytdlp::{Quality, YtdlpConfig};

/// Schema version written by this build. Files without the field parse as 0
/// and are upgraded by [`crate::settings_migration`] before the next save.
pub const SCHEMA_VERSION: u32 = 1;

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
    /// Explicit yt-dlp.exe path; empty = auto-detect.
    pub ytdlp_path: String,
    /// Browser identifier for `--cookies-from-browser`; empty = off.
    pub ytdlp_cookies_from_browser: String,
    /// Preselected height for the next URL prompt; never skips the prompt.
    pub last_stream_height: Option<u32>,
    // ---- Nova-native
    pub volume: f32, // 0..1
    pub muted: bool,
    pub speed: f32,
    pub hwdec: bool,
    /// Native motion smoothing target.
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
    // ---- UI-free media models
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
    /// wholesale so no half-valid configuration reaches disk.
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
            Ok(text) => {
                let text = crate::settings_migration::migrate(&text)
                    .map(|migrated| migrated.json)
                    .unwrap_or(text);
                match serde_json::from_str::<Self>(&text) {
                    Ok(mut settings) => {
                        settings.sanitize();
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
                }
            }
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

    /// Apply everything the Rust engine supports.
    pub fn apply_to_engine(&self, e: &mut Engine) {
        e.hwdec = self.hwdec;
        e.loop_file = self.loop_file;
        e.smooth_motion = self.smooth_motion;
        e.video_enabled = true;
        e.audio_enabled = true;
        e.set_speed(self.speed);
        e.set_volume(self.volume);
        e.set_muted(self.muted);
    }

    pub fn audio_disabled(&self) -> bool {
        false
    }

    pub fn video_disabled(&self) -> bool {
        false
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

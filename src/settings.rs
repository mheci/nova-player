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

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::engine::Engine;
use crate::mpv_scripts::ScriptConfig;
use crate::ytdlp::{Quality, YtdlpConfig};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum BackendKind {
    /// Use mpv when installed, otherwise the native FFmpeg engine.
    #[default]
    Auto,
    Native,
    Mpv,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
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
    pub loop_file: bool,
    pub always_on_top: bool,
    pub preferred_audio_language: String,
    pub preferred_subtitle_language: String,
    pub remember_position: bool,
    pub resume_positions: BTreeMap<String, f64>, // per-file resume points (seconds)
    pub resume_speeds: BTreeMap<String, f32>,    // per-file playback speed
    /// Last local playlist/session, as file or URL strings.
    pub last_playlist: Vec<String>,
    pub last_playlist_index: usize,
    pub window_transparent: bool,
    pub mica: bool,
    pub osc_autohide_secs: f32,
    pub subtitles: bool,
    pub subtitle_scale: f32,
    pub screenshot_dir: Option<PathBuf>,
    /// Last normal window outer rect: [x, y, width, height] in physical pixels.
    pub window_geometry: Option<[i32; 4]>,
    // ---- complete mpv option surface; key = mpv option name without `--`, value = raw string
    pub mpv: BTreeMap<String, String>,
    /// User-selected Lua scripts and script-opts. Loaded by the mpv backend only.
    pub scripts: ScriptConfig,
    /// Forward keys Nova did not consume to mpv scripts. Off by default: script
    /// bindings can collide with Nova's own shortcuts.
    pub forward_unmatched_keys: bool,
    /// Persisted update-notification state (ignored versions, snooze, backoff).
    pub update_notifications: crate::update_notification::PersistedUpdateState,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            backend: BackendKind::Auto,
            mpv_path: String::new(),
            ytdlp_path: String::new(),
            ytdlp_cookies_from_browser: String::new(),
            last_stream_height: None,
            volume: 1.0,
            muted: false,
            speed: 1.0,
            hwdec: true,
            loop_file: false,
            always_on_top: false,
            preferred_audio_language: String::new(),
            preferred_subtitle_language: String::new(),
            remember_position: true,
            resume_positions: BTreeMap::new(),
            resume_speeds: BTreeMap::new(),
            last_playlist: Vec::new(),
            last_playlist_index: 0,
            window_transparent: true,
            mica: true,
            osc_autohide_secs: 2.5,
            subtitles: true,
            subtitle_scale: 1.0,
            screenshot_dir: None,
            window_geometry: None,
            mpv: BTreeMap::new(),
            scripts: ScriptConfig::default(),
            forward_unmatched_keys: false,
            update_notifications: crate::update_notification::PersistedUpdateState::default(),
        }
    }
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

    pub fn path() -> PathBuf {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("nova-player").join("settings.json")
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

    fn sanitize_sources(&mut self) {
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

    fn load_from(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<Self>(&text) {
                Ok(mut settings) => {
                    settings.sanitize_sources();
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
        sanitized.sanitize_sources();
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
    use super::Settings;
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
    fn session_and_speed_fields_round_trip_and_old_configs_default() {
        let mut settings = Settings {
            last_playlist: vec!["a.mp4".into(), "magnet:?xt=urn:btih:abc".into()],
            last_playlist_index: 1,
            ..Settings::default()
        };
        settings.resume_speeds.insert("a.mp4".into(), 1.5);
        let back: Settings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(back.last_playlist, settings.last_playlist);
        assert_eq!(back.last_playlist_index, 1);
        assert_eq!(back.resume_speeds, settings.resume_speeds);

        let old: Settings = serde_json::from_str("{}").unwrap();
        assert!(old.last_playlist.is_empty());
        assert_eq!(old.last_playlist_index, 0);
        assert!(old.resume_speeds.is_empty());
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
    fn window_geometry_round_trips_and_defaults_off() {
        assert_eq!(Settings::default().window_geometry, None);
        let settings = Settings {
            window_geometry: Some([2880, 361, 1280, 760]),
            ..Default::default()
        };
        let json = serde_json::to_string(&settings).unwrap();
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(back.window_geometry, Some([2880, 361, 1280, 760]));
    }
}

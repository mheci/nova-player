//! Settings model + Windows 11-style settings panel.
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

use egui::RichText;
use serde::{Deserialize, Serialize};

use crate::engine::Engine;
use crate::mpv_options::MPV_OPTIONS;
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

    fn load_from(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str(&text) {
                Ok(settings) => settings,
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
        let json =
            serde_json::to_string_pretty(self).map_err(|e| format!("serialize settings: {e}"))?;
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

// ---------------------------------------------------------------- UI

#[derive(Default)]
pub struct SettingsUi {
    pub open: bool,
    pub search: String,
    pub section: String, // "" = all
    pub show_advanced_mpv: bool,
    /// Set when any control changed; the app debounces the disk write.
    pub dirty: bool,
    /// Last rejected script file or option, shown until the next successful edit.
    pub script_error: Option<String>,
}

/// Label above the field in narrow panels; side-by-side when there is room.
/// Every widget gets the remaining width, so no fixed-width control can overflow.
fn field_row(ui: &mut egui::Ui, label: &str, add: impl FnOnce(&mut egui::Ui)) {
    if ui.available_width() >= 260.0 {
        ui.horizontal(|ui| {
            ui.label(label);
            add(ui);
        });
    } else {
        ui.vertical(|ui| {
            ui.label(egui::RichText::new(label).small().color(crate::theme::DIM));
            add(ui);
        });
    }
}

/// Pop-out header: title, close control and a separator. Kept separate from
/// `show` so the header can stay fixed while the settings content scrolls.
pub fn header(ui: &mut egui::Ui, close: &mut bool) {
    ui.horizontal(|ui| {
        ui.heading("Settings");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
            if ui
                .small_button(crate::theme::icons::CLOSE)
                .on_hover_text("Close settings")
                .clicked()
            {
                *close = true;
            }
        });
    });
    ui.separator();
}

pub fn show(ui: &mut egui::Ui, s: &mut Settings, st: &mut SettingsUi, _close: &mut bool) {
    let before = s.clone();
    section(ui, "Backend", |ui| {
        field_row(ui, "Engine", |ui| {
            egui::ComboBox::from_id_salt("backend")
                .selected_text(match s.backend {
                    BackendKind::Auto => "Auto (mpv if installed)",
                    BackendKind::Native => "Native Rust + FFmpeg",
                    BackendKind::Mpv => "mpv",
                })
                .width(ui.available_width().max(120.0))
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut s.backend,
                        BackendKind::Auto,
                        "Auto (mpv if installed)",
                    );
                    ui.selectable_value(
                        &mut s.backend,
                        BackendKind::Native,
                        "Native Rust + FFmpeg",
                    );
                    ui.selectable_value(&mut s.backend, BackendKind::Mpv, "mpv");
                });
        });
        field_row(ui, "mpv.exe", |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut s.mpv_path)
                    .hint_text("auto-detect")
                    .desired_width(ui.available_width()),
            );
        });
        match crate::mpv::find_mpv() {
            Some(p) => {
                ui.label(
                    egui::RichText::new(format!("found: {}", p.display()))
                        .color(crate::theme::DIM)
                        .small(),
                );
            }
            None => {
                ui.label(
                    egui::RichText::new("mpv not found — install mpv or set the path")
                        .color(crate::theme::ACCENT)
                        .small(),
                );
            }
        }
        field_row(ui, "yt-dlp.exe", |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut s.ytdlp_path)
                    .hint_text("auto-detect")
                    .desired_width(ui.available_width()),
            );
        });
        field_row(ui, "Cookies from", |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut s.ytdlp_cookies_from_browser)
                    .hint_text("off")
                    .desired_width(ui.available_width()),
            );
        });
        ui.label(
            egui::RichText::new("Stream URLs: Media ▸ Open URL… (Ctrl+U)")
                .small()
                .color(crate::theme::DIM),
        );
    });

    section(ui, "Playback", |ui| {
        field_row(ui, "Volume", |ui| {
            let mut v = s.volume * 100.0;
            ui.spacing_mut().slider_width = ui.available_width();
            if ui
                .add(egui::Slider::new(&mut v, 0.0..=100.0).suffix("%"))
                .changed()
            {
                s.volume = v / 100.0;
            }
        });
        ui.checkbox(&mut s.muted, "Muted");
        field_row(ui, "Speed", |ui| {
            ui.spacing_mut().slider_width = ui.available_width();
            ui.add(
                egui::Slider::new(&mut s.speed, 0.05..=16.0)
                    .logarithmic(true)
                    .suffix("×"),
            );
        });
        ui.checkbox(&mut s.hwdec, "Hardware decoding (hwdec)");
        ui.checkbox(&mut s.loop_file, "Loop file (loop-file)");
        ui.checkbox(&mut s.remember_position, "Remember playback position");
        ui.checkbox(&mut s.subtitles, "Show sidecar subtitles (SRT/VTT)");
        field_row(ui, "Subtitle size", |ui| {
            ui.spacing_mut().slider_width = ui.available_width();
            ui.add(egui::Slider::new(&mut s.subtitle_scale, 0.6..=2.0).suffix("×"));
        });
        field_row(ui, "Audio lang", |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut s.preferred_audio_language)
                    .desired_width(ui.available_width()),
            );
        });
        field_row(ui, "Sub lang", |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut s.preferred_subtitle_language)
                    .desired_width(ui.available_width()),
            );
        });
    });

    section(ui, "Appearance (Windows 11)", |ui| {
        ui.checkbox(&mut s.mica, "Mica backdrop");
        ui.checkbox(&mut s.window_transparent, "Transparent window background");
        ui.checkbox(&mut s.always_on_top, "Always on top");
        field_row(ui, "OSC auto-hide (s)", |ui| {
            ui.spacing_mut().slider_width = ui.available_width();
            ui.add(egui::Slider::new(&mut s.osc_autohide_secs, 0.5..=10.0));
        });
    });

    // Collapsed by default: the virtualised option table must stay reachable in
    // a narrow panel. Nothing here writes to disk; the app debounces `dirty`.
    egui::CollapsingHeader::new(format!("mpv Lua scripts ({})", s.scripts.files.len()))
        .default_open(false)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            let mpv_backend = matches!(
                crate::playback::resolve_backend(s),
                Ok(crate::playback::Resolved::Mpv(_))
            );
            if !mpv_backend {
                ui.label(
                    RichText::new("Lua scripts need the mpv backend (select mpv, or Auto with mpv installed).")
                        .small()
                        .color(crate::theme::ACCENT),
                );
            }
            ui.label(
                RichText::new("Scripts run arbitrary code with Nova's privileges. Add only files you trust; Nova never downloads scripts.")
                    .small()
                    .color(crate::theme::DIM),
            );
            ui.add_enabled(
                mpv_backend,
                egui::Checkbox::new(
                    &mut s.forward_unmatched_keys,
                    "Forward unmatched keys to mpv scripts",
                ),
            )
            .on_hover_text(
                "Off by default. Script bindings can collide with Nova shortcuts; text fields, menus and panels never forward.",
            );
            if let Some(error) = &st.script_error {
                ui.label(RichText::new(error).small().color(crate::theme::ACCENT));
            }

            let entries = crate::mpv_scripts::script_entries(&s.scripts);
            let mut toggle: Option<(PathBuf, bool)> = None;
            let mut remove: Option<usize> = None;
            egui::ScrollArea::vertical()
                .id_salt("lua-scripts")
                .max_height(140.0)
                .show(ui, |ui| {
                    if entries.is_empty() {
                        ui.label(RichText::new("No scripts added.").small().color(crate::theme::DIM));
                    }
                    for (index, entry) in entries.iter().enumerate() {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let mut enabled = entry.enabled;
                            if ui
                                .add_enabled(mpv_backend, egui::Checkbox::new(&mut enabled, ""))
                                .changed()
                            {
                                toggle = Some((entry.path.clone(), enabled));
                            }
                            let name = entry
                                .path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| entry.path.to_string_lossy().into_owned());
                            let mut hover = entry.path.to_string_lossy().into_owned();
                            if let Some(error) = &entry.error {
                                hover.push('\n');
                                hover.push_str(error);
                            }
                            ui.add(
                                egui::Label::new(RichText::new(name).monospace().small()).truncate(),
                            )
                            .on_hover_text(hover);
                            if entry.missing {
                                ui.label(RichText::new("missing").small().color(crate::theme::ACCENT));
                            } else if entry.error.is_some() {
                                ui.label(RichText::new("invalid").small().color(crate::theme::ACCENT));
                            } else if !entry.enabled {
                                ui.label(RichText::new("off").small().color(crate::theme::DIM));
                            }
                            if ui
                                .small_button(crate::theme::icons::CLOSE)
                                .on_hover_text("Remove script")
                                .clicked()
                            {
                                remove = Some(index);
                            }
                        });
                    }
                });
            if let Some((path, enabled)) = toggle {
                crate::mpv_scripts::set_enabled(&mut s.scripts, &path, enabled);
            }
            if let Some(index) = remove {
                let path = s.scripts.files.remove(index);
                crate::mpv_scripts::set_enabled(&mut s.scripts, &path, true);
                st.script_error = None;
            }
            if ui
                .add_enabled(mpv_backend, egui::Button::new("Add .lua file…"))
                .clicked()
            {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("Lua script", &["lua"])
                    .set_title("Add mpv Lua script")
                    .pick_file()
                {
                    match crate::mpv_scripts::add_script_file(&mut s.scripts, &path) {
                        Ok(_) => st.script_error = None,
                        Err(e) => st.script_error = Some(e.to_string()),
                    }
                }
            }

            ui.separator();
            ui.label(RichText::new("script-opts (prefix keys with the script name)").small());
            ui.label(
                RichText::new("keys: letters, digits, -, _, . · values: no control characters")
                    .small()
                    .color(crate::theme::DIM),
            );
            let mut remove_option = None;
            egui::ScrollArea::vertical()
                .id_salt("lua-script-options")
                .max_height(120.0)
                .show(ui, |ui| {
                    if s.scripts.script_options.is_empty() {
                        ui.label(RichText::new("No options.").small().color(crate::theme::DIM));
                    }
                    for (index, option) in s.scripts.script_options.iter_mut().enumerate() {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.add(
                                egui::TextEdit::singleline(&mut option.key)
                                    .desired_width(ui.available_width() * 0.38)
                                    .hint_text("key"),
                            );
                            ui.add(
                                egui::TextEdit::singleline(&mut option.value)
                                    .desired_width(ui.available_width())
                                    .hint_text("value"),
                            );
                            if ui.small_button("×").on_hover_text("Remove option").clicked() {
                                remove_option = Some(index);
                            }
                        });
                    }
                });
            if let Some(index) = remove_option {
                s.scripts.script_options.remove(index);
            }
            if ui.small_button("Add option").clicked() {
                let mut n = s.scripts.script_options.len() + 1;
                while s
                    .scripts
                    .script_options
                    .iter()
                    .any(|o| o.key == format!("option{n}"))
                {
                    n += 1;
                }
                s.scripts.script_options.push(crate::mpv_scripts::ScriptOption {
                    key: format!("option{n}"),
                    value: String::new(),
                });
            }
            if let Err(e) = crate::mpv_scripts::encode_script_options(&s.scripts.script_options) {
                ui.label(RichText::new(e.to_string()).small().color(crate::theme::ACCENT));
            }
        });

    // ---------------- complete mpv surface (virtualised) ----------------
    egui::CollapsingHeader::new(format!("mpv options ({} documented)", MPV_OPTIONS.len()))
        .default_open(st.show_advanced_mpv)
        .show(ui, |ui| {
            st.show_advanced_mpv = true;
            ui.horizontal(|ui| {
                ui.label("Search");
                ui.add(egui::TextEdit::singleline(&mut st.search).desired_width(150.0));
                if ui.small_button("Clear").clicked() {
                    st.search.clear();
                }
            });
            // One scrollable row: wrapping chips used to push the option list below
            // the docked OSC, where it could not be reached.
            egui::ScrollArea::horizontal()
                .id_salt("mpv-sections")
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(2.0, 2.0);
                        if ui.selectable_label(st.section.is_empty(), "All").clicked() {
                            st.section.clear();
                        }
                        for &sec in sections() {
                            if ui.selectable_label(st.section == sec, sec).clicked() {
                                st.section = sec.to_owned();
                            }
                        }
                    });
                });
            let q = st.search.to_lowercase();
            let filtered: Vec<_> = MPV_OPTIONS
                .iter()
                .filter(|o| option_matches(o, &q, &st.section))
                .collect();
            ui.label(
                egui::RichText::new(format!("{} matching options", filtered.len()))
                    .small()
                    .color(crate::theme::DIM),
            );
            if filtered.is_empty() {
                ui.label(egui::RichText::new("no matching options").color(crate::theme::DIM));
            } else {
                // Only the visible rows are laid out. A fixed row height keeps the
                // viewport stable and prevents 754 full rows from blanking the panel.
                egui::ScrollArea::vertical()
                    .id_salt("mpv-options")
                    .max_height(240.0)
                    .auto_shrink([false, false])
                    .show_rows(ui, crate::theme::MPV_ROW_H, filtered.len(), |ui, rows| {
                        for i in rows {
                            mpv_option_row(ui, s, filtered[i]);
                        }
                    });
            }
        });

    if ui.button("Save settings").clicked() {
        st.dirty = false;
        s.save();
    }
    if &before != s {
        st.dirty = true;
    }
}

/// Cheap, testable filter used by the virtualised option table.
fn option_matches(opt: &crate::mpv_options::MpvOption, query: &str, section: &str) -> bool {
    if !section.is_empty() && opt.section != section {
        return false;
    }
    if query.is_empty() {
        return true;
    }
    opt.name.to_lowercase().contains(query)
        || opt.doc.to_lowercase().contains(query)
        || opt.section.to_lowercase().contains(query)
}

fn choice_change(current: &str, selected: &str, first_choice: &str) -> Option<String> {
    let initial = if current.is_empty() {
        first_choice
    } else {
        current
    };
    (selected != initial).then(|| selected.to_owned())
}

fn section(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    egui::CollapsingHeader::new(title)
        .default_open(true)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            add(ui);
        });
    ui.add_space(2.0);
}

fn sections() -> &'static [&'static str] {
    static SECTIONS: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    SECTIONS.get_or_init(|| {
        let mut v: Vec<&'static str> = MPV_OPTIONS.iter().map(|o| o.section).collect();
        v.sort_unstable();
        v.dedup();
        v
    })
}

fn mpv_option_row(ui: &mut egui::Ui, s: &mut Settings, opt: &crate::mpv_options::MpvOption) {
    let key = opt.name.to_owned();
    let current = s.mpv.get(&key).cloned().unwrap_or_default();
    let mut changed: Option<String> = None;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        let label = egui::Label::new(
            egui::RichText::new(format!("--{} {}", opt.name, opt.arg))
                .monospace()
                .small(),
        )
        .truncate();
        ui.add(label)
            .on_hover_text(format!("{}\n\n{}", opt.arg, opt.doc));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if !current.is_empty() && ui.small_button("×").on_hover_text("reset").clicked() {
                changed = Some(String::new());
            }
            if opt.choices.is_empty() {
                if !opt.takes_value {
                    let mut on = matches!(current.as_str(), "yes" | "true" | "1" | "on");
                    if ui.checkbox(&mut on, "").changed() {
                        changed = Some(if on { "yes".into() } else { "no".into() });
                    }
                } else {
                    let mut text = current.clone();
                    if ui
                        .add(egui::TextEdit::singleline(&mut text).desired_width(110.0))
                        .changed()
                    {
                        changed = Some(text);
                    }
                }
            } else {
                let initial = if current.is_empty() {
                    opt.choices[0].to_owned()
                } else {
                    current.clone()
                };
                let mut sel = initial.clone();
                egui::ComboBox::from_id_salt(format!("mpv-{}", opt.name))
                    .selected_text(sel.clone())
                    .width(100.0)
                    .show_ui(ui, |ui| {
                        for c in opt.choices {
                            ui.selectable_value(&mut sel, c.to_string(), *c);
                        }
                    });
                if let Some(value) = choice_change(&current, &sel, opt.choices[0]) {
                    changed = Some(value);
                }
            }
        });
    });

    // Persistence is debounced by the app; never write to disk from a row.
    if let Some(v) = changed {
        if v.is_empty() {
            s.mpv.remove(&key);
        } else {
            s.mpv.insert(key, v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{choice_change, option_matches, sections, Settings};
    use crate::mpv_options::MPV_OPTIONS;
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
    fn mpv_option_filter_and_virtual_row_height_are_sane() {
        const { assert!(crate::theme::MPV_ROW_H > 0.0) };
        assert!(!sections().is_empty());
        let all: Vec<_> = MPV_OPTIONS
            .iter()
            .filter(|o| option_matches(o, "", ""))
            .collect();
        assert_eq!(all.len(), MPV_OPTIONS.len());
        let name = MPV_OPTIONS[0].name.to_lowercase();
        let filtered: Vec<_> = MPV_OPTIONS
            .iter()
            .filter(|o| option_matches(o, &name, ""))
            .collect();
        assert!(!filtered.is_empty());
        assert!(filtered.len() < MPV_OPTIONS.len());
        let section = MPV_OPTIONS[0].section;
        assert!(MPV_OPTIONS.iter().any(|o| option_matches(o, "", section)));
        assert!(!MPV_OPTIONS
            .iter()
            .any(|o| option_matches(o, "zzzz-no-such-option", "")));
    }

    #[test]
    fn unset_combo_default_is_not_a_per_frame_change() {
        assert_eq!(choice_change("", "auto", "auto"), None);
        assert_eq!(choice_change("", "no", "auto"), Some("no".into()));
        assert_eq!(choice_change("auto", "auto", "auto"), None);
        assert_eq!(choice_change("auto", "no", "auto"), Some("no".into()));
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

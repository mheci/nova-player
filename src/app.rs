//! Nova Player UI — conventional video-player layout (VLC/MBC-style) on Windows 11.
//!
//! Custom titlebar · menu bar · video canvas · auto-hiding on-screen controls (OSC) ·
//! playlist panel · settings panel · drag & drop · keyboard shortcuts · fullscreen.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui::{Align, Color32, Layout, Pos2, Rect, RichText, Sense, Stroke, Vec2};

use windows::Win32::Foundation::HWND;

use crate::diag;
use crate::engine;
use crate::mpv_scripts::KeyForwardingPolicy;
use crate::playback::{self, Playback};
use crate::player::{self, Playlist};
use crate::settings::{self, BackendKind, Settings, SettingsUi};
use crate::subs;
use crate::theme;
use crate::url_ui::{UrlAction, UrlPlaybackRequest, UrlUi, UrlUiConfig};

const VIDEO_BG: Color32 = Color32::BLACK;

// The OSC is a rounded pill that floats over the video on the native backend.
// For mpv a constant slim bottom band is reserved so its topmost overlay HWND
// never covers the bar; the band depends only on error state, never auto-hide.
fn osc_body_h(with_error: bool) -> f32 {
    theme::OSC_CONTROL_H
        + if with_error {
            theme::OSC_ERROR_H + 4.0
        } else {
            0.0
        }
}

fn osc_reserve(with_error: bool) -> f32 {
    osc_body_h(with_error) + theme::OSC_PAD_Y * 2.0 + theme::OSC_BOTTOM_GAP + 2.0
}

fn osc_transport_width() -> f32 {
    theme::OSC_BUTTON_H * 4.0 + theme::OSC_ITEM_GAP * 3.0
}

fn osc_right_width() -> f32 {
    osc_transport_width()
        + theme::OSC_GROUP_GAP
        + theme::OSC_VOLUME_W
        + theme::OSC_ITEM_GAP * 2.0
        + theme::OSC_SPEED_W
        + theme::OSC_BUTTON_H
}

pub struct NovaPlayer {
    // player state
    playback: Option<Playback>,
    parent_hwnd: Option<HWND>,
    video_child: Option<HWND>,
    pending_open: Option<PathBuf>,
    playlist: Playlist,
    texture: Option<egui::TextureHandle>,
    /// 20x20 Nova icon for the custom titlebar (the taskbar icon is set in main.rs).
    icon: Option<egui::TextureHandle>,
    /// Real (downsampled) video-frame backdrop for the native HUD; never used for mpv.
    hud_blur: Option<egui::TextureHandle>,
    last_hud_blur: Instant,
    paused: bool,
    volume: f32,
    muted: bool,
    speed: f32,
    seeking: bool,
    // UI state
    settings: Settings,
    settings_ui: SettingsUi,
    show_playlist: bool,
    show_settings: bool,
    fullscreen: bool,
    /// Narrow-window volume popup, opened from the mute icon.
    volume_popup: bool,
    osc_last_active: Instant,
    osc_hover: bool,
    error: Option<String>,
    mica_applied: bool,
    title: String,
    scrub: Option<f64>, // transient seek position while dragging
    subtitles: Option<subs::Subtitles>,
    eof_handled: bool,
    window_level_applied: Option<bool>,
    settings_dirty: bool,
    last_settings_change: Instant,
    ffmpeg_ok: bool,
    volume_pending: Option<f32>,
    last_volume_send: Instant,
    last_engine_poll: Instant,
    engine_error_shown: Option<String>,
    startup_notice_pending: bool,
    // in-app URL flow
    url_ui: UrlUi,
    pending_url_play: Option<UrlPlaybackRequest>,
    retry_url: Option<String>,
}

impl NovaPlayer {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let icon_img = egui::ColorImage::from_rgba_unmultiplied(
            [256, 256],
            include_bytes!("../assets/nova.rgba"),
        );
        let icon = Some(cc.egui_ctx.load_texture(
            "nova-window-icon",
            icon_img,
            egui::TextureOptions::LINEAR,
        ));
        let settings = Settings::load();
        let backup_notice = settings_backup_notice();
        let had_notice = backup_notice.is_some();
        let volume = settings.volume;
        let muted = settings.muted;
        let speed = settings.speed;
        let url_config = Self::url_config_for(&settings);
        NovaPlayer {
            playback: None,
            parent_hwnd: None,
            video_child: None,
            pending_open: None,
            playlist: Playlist::default(),
            texture: None,
            icon,
            hud_blur: None,
            last_hud_blur: Instant::now(),
            paused: false,
            volume,
            muted,
            speed,
            seeking: false,
            settings,
            settings_ui: SettingsUi::default(),
            show_playlist: false,
            show_settings: false,
            fullscreen: false,
            volume_popup: false,
            osc_last_active: Instant::now(),
            osc_hover: false,
            error: backup_notice,
            mica_applied: false,
            title: "Nova Player".into(),
            scrub: None,
            subtitles: None,
            eof_handled: false,
            window_level_applied: None,
            settings_dirty: false,
            last_settings_change: Instant::now(),
            ffmpeg_ok: engine::ffmpeg_available(),
            volume_pending: None,
            last_volume_send: Instant::now(),
            last_engine_poll: Instant::now(),
            engine_error_shown: None,
            startup_notice_pending: had_notice,
            url_ui: UrlUi::new(url_config),
            pending_url_play: None,
            retry_url: None,
        }
    }

    fn url_config_for(settings: &Settings) -> UrlUiConfig {
        let backend = match playback::resolve_backend(settings) {
            Ok(playback::Resolved::Native) => BackendKind::Native,
            Ok(playback::Resolved::Mpv(_)) => BackendKind::Mpv,
            Err(_) => settings.backend,
        };
        let browser = settings.ytdlp_cookies_from_browser.trim();
        UrlUiConfig {
            backend,
            ytdlp_path: settings.ytdlp_path.clone(),
            cookies_from_browser: if browser.is_empty() {
                None
            } else {
                Some(browser.to_owned())
            },
            extra_args: Vec::new(),
            preferred_height: settings.last_stream_height,
            max_dialog_width: 560.0,
        }
    }

    /// Start the in-app URL flow. Safe to call before the window exists: the
    /// metadata worker needs no HWND, and playback is deferred until one exists.
    pub fn open_url_arg(&mut self, url: &str) {
        self.url_ui.set_config(Self::url_config_for(&self.settings));
        self.retry_url = None;
        if !self.url_ui.begin(url) {
            diag::error("a URL flow is already active; ignoring the new URL");
        }
    }

    fn begin_url_input(&mut self) {
        self.url_ui.set_config(Self::url_config_for(&self.settings));
        self.retry_url = None;
        self.url_ui.begin_url_input();
    }

    /// One place for every user-visible failure: log it, then show it in the docked bar.
    fn fail(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        diag::error(&msg);
        self.error = Some(msg);
    }

    /// Flush pending settings immediately (track change / quit must not lose them).
    fn save_settings_now(&mut self) {
        self.settings_dirty = false;
        if let Err(e) = self.settings.try_save() {
            self.fail(format!("Could not save settings: {e}"));
        }
    }

    /// Coalesce slider-driven settings writes into one save per idle moment.
    fn settings_changed(&mut self) {
        self.settings_dirty = true;
        self.last_settings_change = Instant::now();
    }

    /// Send at most one volume command per 50 ms during a slider drag; the UI
    /// value updates immediately, the final value always reaches the backend.
    fn flush_volume(&mut self, force: bool) {
        let Some(v) = self.volume_pending else { return };
        if force || self.last_volume_send.elapsed() >= Duration::from_millis(50) {
            if let Some(p) = &mut self.playback {
                p.set_volume(v);
            }
            self.volume_pending = None;
            self.last_volume_send = Instant::now();
        }
    }

    pub fn open_paths(&mut self, paths: Vec<PathBuf>) {
        let mut media: Vec<PathBuf> = Vec::new();
        for p in paths {
            if p.is_dir() {
                match self.playlist.add_folder(&p) {
                    Ok(_) => {}
                    Err(e) => self.fail(e),
                }
            } else if p.is_file() {
                media.push(p);
            }
        }
        if media.is_empty() {
            return;
        }
        let first = media[0].clone();
        for m in media {
            self.playlist.add(m);
        }
        self.playlist.retain_current(&first);
        self.play_index(self.playlist.index);
    }

    fn handle_url_action(&mut self, action: UrlAction) {
        match action {
            UrlAction::Cancelled => self.retry_url = None,
            UrlAction::Play(request) => self.play_url(request),
        }
    }

    fn url_mpv_args(&mut self, request: &UrlPlaybackRequest) -> Vec<String> {
        match Self::url_mpv_args_from(&self.settings, request) {
            Ok(args) => args,
            Err(e) => {
                self.fail(e);
                Vec::new()
            }
        }
    }

    fn url_mpv_args_from(
        settings: &Settings,
        request: &UrlPlaybackRequest,
    ) -> Result<Vec<String>, String> {
        let cfg = settings.ytdlp_config();
        let mut args = vec!["--ytdl=yes".to_owned()];
        let exe = cfg.resolve_executable()?;
        let path = exe.to_string_lossy();
        if path.contains([',', ';', '[', ']']) {
            return Err(
                "yt-dlp path contains mpv list delimiters; move it to a folder without commas, semicolons, or brackets"
                    .into(),
            );
        }
        args.push(format!("--script-opts=ytdl_hook-ytdl_path={path}"));
        if let Some(browser) = cfg.cookies_from_browser.as_deref() {
            args.push(format!(
                "--ytdl-raw-options-append=cookies-from-browser={browser}"
            ));
        }
        args.push("--ytdl-raw-options-append=no-playlist=".to_owned());
        // Exact prompt selection always follows user/global URL options.
        args.extend(request.mpv_args.iter().cloned());
        Ok(args)
    }

    fn play_url(&mut self, request: UrlPlaybackRequest) {
        self.playback = None;
        self.texture = None;
        self.hud_blur = None;
        self.subtitles = None; // no sidecar discovery for URLs
        self.eof_handled = false;
        self.paused = false;
        self.title = if request.title.is_empty() {
            "Stream".to_owned()
        } else {
            request.title.clone()
        };
        if let Some(height) = request.height {
            self.settings.last_stream_height = Some(height);
            self.settings_changed();
        }
        let url = std::path::PathBuf::from(&request.url);
        let headers = request.http_headers.clone().unwrap_or_default();
        let result = match request.backend {
            BackendKind::Native => {
                if request.audio_only {
                    self.settings.mpv.insert("vid".to_owned(), "no".to_owned());
                }
                let result = Playback::open_with_headers(
                    &url,
                    &self.settings,
                    self.video_child,
                    None,
                    headers,
                );
                if request.audio_only {
                    self.settings.mpv.remove("vid");
                }
                result
            }
            BackendKind::Mpv => {
                let Some(parent) = self.parent_hwnd else {
                    self.pending_url_play = Some(request);
                    return;
                };
                if self.video_child.is_none() {
                    self.video_child = crate::win32::create_video_overlay(parent);
                    if self.video_child.is_none() {
                        self.fail("Could not create the mpv video window");
                        return;
                    }
                }
                let extra_args = self.url_mpv_args(&request);
                let info = crate::probe::MediaInfo {
                    title: Some(request.title.clone()),
                    duration: request.duration.unwrap_or(0.0),
                    has_audio: true,
                    has_video: !request.audio_only,
                    ..Default::default()
                };
                Playback::open_with_headers_and_args(
                    &url,
                    &self.settings,
                    self.video_child,
                    None,
                    Vec::new(),
                    extra_args,
                    Some(info),
                )
            }
            BackendKind::Auto => Err("resolve the playback backend before opening a URL".into()),
        };
        match result {
            Ok(p) => {
                self.playback = Some(p);
                self.error = None;
                self.retry_url = None;
            }
            Err(e) => {
                self.playback = None;
                self.retry_url = Some(request.url.clone());
                self.fail(e);
            }
        }
    }

    fn open_dialog(&mut self) {
        if let Some(files) = rfd::FileDialog::new()
            .add_filter("Media", player::MEDIA_EXTS)
            .add_filter("All files", &["*"])
            .set_title("Open media")
            .pick_files()
        {
            self.open_paths(files);
        }
    }

    fn open_folder_dialog(&mut self) {
        if let Some(dir) = rfd::FileDialog::new()
            .set_title("Open folder")
            .pick_folder()
        {
            self.open_paths(vec![dir]);
        }
    }

    fn play_index(&mut self, index: usize) {
        let Some(path) = self.playlist.items.get(index).cloned() else {
            return;
        };
        self.playlist.index = index;
        self.open_file(&path);
    }

    fn open_file(&mut self, path: &std::path::Path) {
        #[allow(clippy::let_underscore_must_use)]
        let _ = self.url_ui.cancel();
        self.retry_url = None;
        if !path.is_file() {
            self.fail(format!("File not found: {}", path.display()));
            return;
        }
        if self.settings_dirty {
            self.save_settings_now();
        }
        // mpv needs the child HWND; defer opening until the window exists.
        match playback::resolve_backend(&self.settings) {
            Ok(playback::Resolved::Mpv(_)) => {
                let Some(parent) = self.parent_hwnd else {
                    self.pending_open = Some(path.to_owned());
                    return;
                };
                if self.video_child.is_none() {
                    self.video_child = crate::win32::create_video_overlay(parent);
                    if self.video_child.is_none() {
                        self.fail("Could not create the mpv video window");
                        return;
                    }
                }
            }
            Ok(playback::Resolved::Native) => {
                if let Some(child) = self.video_child {
                    crate::win32::hide_video_overlay(child);
                }
            }
            Err(err) => {
                self.playback = None;
                self.fail(err);
                return;
            }
        }

        self.playback = None; // drop old pipelines / mpv process first
        self.texture = None;
        self.hud_blur = None;
        self.subtitles = None;
        self.eof_handled = false;
        let start_at = if self.settings.remember_position {
            self.settings
                .resume_positions
                .get(&path.to_string_lossy().to_string())
                .copied()
        } else {
            None
        };
        match Playback::open(path, &self.settings, self.video_child, start_at) {
            Ok(p) => {
                if self.settings.subtitles {
                    self.subtitles = subs::load_for(path);
                }
                self.title = player::title_of(path);
                if self.startup_notice_pending {
                    self.startup_notice_pending = false;
                } else {
                    self.error = None;
                }
                let unsupported = !p.has_video() && !p.has_audio();
                self.playback = Some(p);
                self.paused = false;
                if unsupported {
                    self.fail(format!(
                        "No playable audio or video streams in {}",
                        path.display()
                    ));
                }
            }
            Err(err) => {
                self.playback = None;
                self.fail(err);
            }
        }
    }

    fn next(&mut self) {
        if let Some(i) = self.playlist.next_index() {
            self.play_index(i);
        }
    }

    fn prev(&mut self) {
        if let Some(i) = self.playlist.prev_index() {
            self.play_index(i);
        }
    }

    fn toggle_pause(&mut self) {
        // pressing play at EOF restarts from the beginning (conventional behavior)
        if self.paused && self.at_end() {
            self.seek_to(0.0);
            self.eof_handled = false;
        }
        self.paused = !self.paused;
        if let Some(p) = &mut self.playback {
            p.set_paused(self.paused);
        }
    }

    fn at_end(&self) -> bool {
        self.playback
            .as_ref()
            .map(Playback::eof_reached)
            .unwrap_or(false)
    }

    fn stop(&mut self) {
        if let Some(p) = &mut self.playback {
            p.seek(0.0);
            p.set_paused(true);
        }
        self.paused = true;
        self.eof_handled = false;
    }

    fn seek_by(&mut self, delta: f64) {
        if let Some(p) = &self.playback {
            let at = p.position() + delta;
            self.seek_to(at.clamp(0.0, p.duration().max(0.0)));
        }
    }

    fn seek_to(&mut self, at: f64) {
        self.eof_handled = false;
        // Drop the old blurred backdrop so the HUD cannot show a stale frame.
        self.hud_blur = None;
        if let Some(p) = &mut self.playback {
            let at = at.clamp(0.0, p.duration().max(0.0));
            p.seek(at);
        }
    }

    fn set_speed(&mut self, speed: f32) {
        self.speed = speed.clamp(0.05, 16.0);
        if let Some(p) = &mut self.playback {
            p.set_speed(self.speed);
        }
        self.settings.speed = self.speed;
        self.settings_changed();
    }

    fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
        self.volume_pending = Some(self.volume);
        self.settings.volume = self.volume;
        self.settings_changed();
        self.flush_volume(false);
    }

    fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if let Some(p) = &mut self.playback {
            p.set_muted(self.muted);
        }
        self.settings.muted = self.muted;
        self.settings_changed();
    }

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.fullscreen = !self.fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
        self.osc_last_active = Instant::now();
    }

    fn save_resume(&mut self) {
        if !self.settings.remember_position {
            return;
        }
        if let Some(p) = &self.playback {
            let key = p.path().to_string_lossy().to_string();
            let pos = p.position();
            let dur = p.duration();
            if pos > 5.0 && (dur <= 0.0 || pos < dur - 5.0) {
                self.settings.resume_positions.insert(key, pos);
            } else {
                self.settings.resume_positions.remove(&key);
            }
            if let Err(e) = self.settings.try_save() {
                self.fail(format!("Could not save resume position: {e}"));
            }
        }
    }

    // mpv-style keybindings (defaults) + conventional player keys (VLC/MBC style)
    fn keyboard(&mut self, ctx: &egui::Context) {
        // never steal keystrokes from search fields / text editors
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        let mut actions: Vec<Action> = Vec::new();
        let mut consumed: Vec<(egui::Key, egui::Modifiers)> = Vec::new();
        let fullscreen = self.fullscreen;
        let show_settings = self.show_settings;
        ctx.input_mut(|i| {
            let mut push = |a: Action, key: egui::Key, mods: egui::Modifiers| {
                if i.key_pressed(key) && i.modifiers == mods {
                    consumed.push((key, mods));
                    actions.push(a);
                }
            };
            let none = egui::Modifiers::NONE;
            let shift = egui::Modifiers::SHIFT;
            let ctrl = egui::Modifiers::CTRL;
            push(Action::TogglePause, egui::Key::Space, none);
            push(Action::TogglePause, egui::Key::P, none); // mpv
            push(Action::TogglePause, egui::Key::K, none); // VLC
            push(Action::Seek(-5.0), egui::Key::ArrowLeft, none);
            push(Action::Seek(5.0), egui::Key::ArrowRight, none);
            push(Action::Seek(-1.0), egui::Key::ArrowLeft, shift);
            push(Action::Seek(1.0), egui::Key::ArrowRight, shift);
            push(Action::Seek(-60.0), egui::Key::ArrowLeft, ctrl);
            push(Action::Seek(60.0), egui::Key::ArrowRight, ctrl);
            push(Action::Volume(-5.0), egui::Key::ArrowDown, none);
            push(Action::Volume(5.0), egui::Key::ArrowUp, none);
            push(Action::Volume(-5.0), egui::Key::Num9, none); // mpv
            push(Action::Volume(5.0), egui::Key::Num0, none); // mpv
            push(Action::Volume(-5.0), egui::Key::Minus, none);
            push(Action::Volume(5.0), egui::Key::Equals, none);
            push(Action::Mute, egui::Key::M, none);
            push(Action::Fullscreen, egui::Key::F, none);
            push(Action::Fullscreen, egui::Key::F11, none);
            push(Action::Next, egui::Key::PageDown, none);
            push(Action::Prev, egui::Key::PageUp, none);
            push(Action::Stop, egui::Key::S, none);
            push(Action::Quit, egui::Key::Q, none);
            push(Action::SpeedDown, egui::Key::OpenBracket, none); // mpv [
            push(Action::SpeedUp, egui::Key::CloseBracket, none); // mpv ]
            push(Action::SpeedReset, egui::Key::Backslash, none); // mpv \
            push(Action::Open, egui::Key::O, ctrl);
            push(Action::OpenUrl, egui::Key::U, ctrl);
            push(Action::TogglePlaylist, egui::Key::L, none);
            push(Action::ToggleSettings, egui::Key::Comma, ctrl);
            // number keys 1-9: seek to N0% (conventional)
            let pct_keys = [
                egui::Key::Num1,
                egui::Key::Num2,
                egui::Key::Num3,
                egui::Key::Num4,
                egui::Key::Num5,
                egui::Key::Num6,
                egui::Key::Num7,
                egui::Key::Num8,
                egui::Key::Num9,
            ];
            for (n, key) in pct_keys.iter().enumerate() {
                if i.key_pressed(*key) && i.modifiers == none {
                    consumed.push((*key, none));
                    actions.push(Action::SeekPercent((n as f64 + 1.0) * 0.1));
                }
            }
            if i.key_pressed(egui::Key::Escape) {
                if fullscreen {
                    consumed.push((egui::Key::Escape, i.modifiers));
                    actions.push(Action::Fullscreen);
                } else if show_settings {
                    consumed.push((egui::Key::Escape, i.modifiers));
                    actions.push(Action::ToggleSettings);
                }
            }
        });
        for a in actions {
            self.run_action(a, ctx);
        }
        self.forward_unconsumed_keys(ctx, &consumed);
    }

    /// Only after Nova's own shortcuts have claimed their keys. A key press is
    /// forwarded once, never on repeat, and never while UI owns keyboard input.
    fn forward_unconsumed_keys(
        &mut self,
        ctx: &egui::Context,
        consumed: &[(egui::Key, egui::Modifiers)],
    ) {
        if !forwarding_guard(
            self.settings.forward_unmatched_keys,
            self.playback.as_ref().is_some_and(Playback::is_mpv),
            ctx.egui_wants_keyboard_input()
                || self.show_settings
                || self.show_playlist
                || self.volume_popup
                || self.url_ui.is_active()
                || egui::Popup::is_any_open(ctx),
        ) {
            return;
        }
        let policy = KeyForwardingPolicy {
            enabled: true,
            mpv_active: true,
            video_focused: true,
        };
        let names: Vec<String> = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|event| {
                    let egui::Event::Key { key, modifiers, .. } = event else {
                        return None;
                    };
                    let used = consumed.iter().any(|(k, m)| k == key && m == modifiers);
                    policy.map_unconsumed_egui_event(event, used).ok().flatten()
                })
                .collect()
        });
        for name in names {
            if let Some(p) = &mut self.playback {
                p.keypress(&name);
            }
        }
    }

    fn run_action(&mut self, a: Action, ctx: &egui::Context) {
        self.osc_last_active = Instant::now();
        match a {
            Action::TogglePause => self.toggle_pause(),
            Action::Seek(d) => self.seek_by(d),
            Action::SeekPercent(p) => {
                if let Some(pb) = &self.playback {
                    let dur = pb.duration();
                    self.seek_to((p * dur).clamp(0.0, dur));
                }
            }
            Action::Volume(d) => {
                let v = self.volume + d / 100.0;
                self.set_volume(v);
            }
            Action::Mute => self.set_muted(!self.muted),
            Action::Fullscreen => self.toggle_fullscreen(ctx),
            Action::Next => self.next(),
            Action::Prev => self.prev(),
            Action::Stop => self.stop(),
            Action::Quit => {
                self.save_resume();
                self.save_settings_now();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Action::SpeedUp => self.set_speed(self.speed * 1.1),
            Action::SpeedDown => self.set_speed(self.speed / 1.1),
            Action::SpeedReset => self.set_speed(1.0),
            Action::Open => self.open_dialog(),
            Action::OpenUrl => self.begin_url_input(),
            Action::TogglePlaylist => self.show_playlist = !self.show_playlist,
            Action::ToggleSettings => self.show_settings = !self.show_settings,
        }
    }
}

/// Cheap, testable gate: scripts never receive keys unless forwarding is on,
/// mpv owns playback, and no text field, modal, panel or menu owns input.
fn forwarding_guard(enabled: bool, mpv_active: bool, ui_blocked: bool) -> bool {
    enabled && mpv_active && !ui_blocked
}

enum Action {
    OpenUrl,
    TogglePause,
    Seek(f64),
    SeekPercent(f64),
    Volume(f32),
    Mute,
    Fullscreen,
    Next,
    Prev,
    Stop,
    Quit,
    SpeedUp,
    SpeedDown,
    SpeedReset,
    Open,
    TogglePlaylist,
    ToggleSettings,
}

impl eframe::App for NovaPlayer {
    fn ui(&mut self, root: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = root.ctx().clone();

        if self.settings_dirty && self.last_settings_change.elapsed() >= Duration::from_millis(400)
        {
            self.save_settings_now();
        }
        self.flush_volume(false);
        self.url_ui.set_config(Self::url_config_for(&self.settings));
        if self.last_engine_poll.elapsed() >= Duration::from_millis(250) {
            self.last_engine_poll = Instant::now();
            let current = match &self.playback {
                Some(Playback::Native(e)) => e.error(),
                _ => None,
            };
            if current != self.engine_error_shown {
                match &current {
                    Some(e) => self.fail(e.clone()),
                    None => self.error = None,
                }
                self.engine_error_shown = current;
            }
        }
        if self.window_level_applied != Some(self.settings.always_on_top) {
            let level = if self.settings.always_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
            self.window_level_applied = Some(self.settings.always_on_top);
        }

        // ---- native window handle + Windows 11 Mica (once)
        #[cfg(windows)]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(handle) = frame.window_handle() {
                if let RawWindowHandle::Win32(w) = handle.as_raw() {
                    let hwnd = HWND(w.hwnd.get() as *mut core::ffi::c_void);
                    self.parent_hwnd = Some(hwnd);
                    if !self.mica_applied {
                        crate::win32::apply_window_chrome(hwnd, self.settings.mica);
                        self.mica_applied = true;
                    }
                }
            }
            if let Some(path) = self.pending_open.take() {
                if self.parent_hwnd.is_some() {
                    self.open_file(&path);
                } else {
                    self.pending_open = Some(path);
                }
            }
            if let Some(request) = self.pending_url_play.clone() {
                if self.parent_hwnd.is_some() {
                    self.pending_url_play = None;
                    self.play_url(request);
                }
            }
            if let (Some(hwnd), false) = (self.parent_hwnd, self.fullscreen) {
                crate::win32::ensure_resizable(hwnd);
            }
        }

        // ---- keyboard
        self.keyboard(&ctx);

        // ---- drag & drop (subtitle files attach to the current video)
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            let (subs, media): (Vec<_>, Vec<_>) =
                dropped.into_iter().partition(|p| subs::is_subtitle(p));
            if let Some(path) = subs.into_iter().next() {
                match subs::load(&path) {
                    Ok(track) => {
                        self.subtitles = Some(track);
                        self.error = None;
                    }
                    Err(e) => {
                        self.fail(format!("Could not load subtitles {}: {e}", path.display()))
                    }
                }
            }
            if !media.is_empty() {
                self.open_paths(media);
            }
        }

        let mpv_mode = self
            .playback
            .as_ref()
            .map(Playback::is_mpv)
            .unwrap_or(false);
        if mpv_mode
            && !self
                .playback
                .as_mut()
                .map(Playback::is_alive)
                .unwrap_or(false)
        {
            self.playback = None;
            self.fail(
                "mpv exited or its IPC connection failed (see %APPDATA%\\nova-player\\nova.log)",
            );
            self.paused = true;
        }

        // ---- pull newest decoded frame (native backend only)
        if let Some(p) = &self.playback {
            if let Some(frame) = p.try_recv_frame() {
                let img = egui::ColorImage::from_rgba_unmultiplied(
                    [frame.width as usize, frame.height as usize],
                    &frame.rgba,
                );
                match &mut self.texture {
                    Some(t) => t.set(img, egui::TextureOptions::LINEAR),
                    None => {
                        self.texture =
                            Some(ctx.load_texture("video", img, egui::TextureOptions::LINEAR))
                    }
                }
                if self.last_hud_blur.elapsed() >= Duration::from_millis(150) {
                    self.last_hud_blur = Instant::now();
                    let blurred = blurred_hud_image(&frame);
                    match &mut self.hud_blur {
                        Some(t) => t.set(blurred, egui::TextureOptions::LINEAR),
                        None => {
                            self.hud_blur = Some(ctx.load_texture(
                                "hud-blurred-video",
                                blurred,
                                egui::TextureOptions::LINEAR,
                            ))
                        }
                    }
                }
            }
        }
        // end-of-file handling (once per track): loop, advance, or stay on last frame
        if !self.eof_handled && self.at_end() && !self.paused && !self.seeking {
            self.eof_handled = true;
            let looping = self
                .playback
                .as_ref()
                .map(Playback::loop_file)
                .unwrap_or(false);
            if looping {
                // mpv owns loop-file; don't fight it with a second absolute seek.
                if !mpv_mode {
                    self.seek_to(0.0);
                }
            } else if let Some(i) = self.playlist.next_index() {
                self.play_index(i);
            } else {
                // No playable successor: stay on the last frame, paused.
                self.paused = true;
                if let Some(p) = &mut self.playback {
                    p.set_paused(true);
                }
            }
        }

        // ---- OSC visibility. mpv's overlay is a native window above egui, so in
        // windowed mode the controls are docked below it. In fullscreen they auto-hide
        // so the video can use the whole screen; mouse movement brings them back.
        let osc_secs = self.settings.osc_autohide_secs;
        let osc_visible = self.osc_hover
            || self.paused
            || self.show_settings
            || self.error.is_some()
            || self.osc_last_active.elapsed() < Duration::from_secs_f32(osc_secs)
            || self.scrub.is_some()
            || self.playback.is_none()
            || mpv_mode; // mpv's topmost overlay needs a permanently visible bar
        if !osc_visible {
            self.osc_hover = false; // a stale hover would pin the OSC open forever
        }

        // ================= custom titlebar =================
        if !self.fullscreen {
            egui::Panel::top("titlebar")
                .exact_size(theme::TITLEBAR_H)
                .frame(
                    egui::Frame::NONE
                        .fill(Color32::TRANSPARENT)
                        .inner_margin(egui::Margin {
                            left: theme::TITLEBAR_PAD_LEFT as i8,
                            right: theme::TITLEBAR_PAD_RIGHT as i8,
                            top: theme::TITLEBAR_PAD_TOP as i8,
                            bottom: 0,
                        }),
                )
                .show(root, |ui| {
                    let bar = ui.max_rect();
                    let icon = |s: &str| RichText::new(s).size(15.0);
                    let button_size = Vec2::new(theme::TITLEBAR_BUTTON_W, theme::TITLEBAR_BUTTON_H);
                    // One horizontal row: a real icon texture, an ellipsizing
                    // title/subtitle, then the window controls. The truncating
                    // label yields space to the right-hand cluster instead of
                    // clipping long media titles.
                    let controls_right = ui
                        .horizontal_centered(|ui| {
                            if let Some(tex) = &self.icon {
                                ui.add(
                                    egui::Image::from_texture((
                                        tex.id(),
                                        Vec2::splat(theme::WINDOW_ICON_SIZE),
                                    ))
                                    .corner_radius(5),
                                );
                            }
                            ui.add_space(8.0);
                            let mut job = egui::text::LayoutJob::default();
                            job.append(
                                &self.title,
                                0.0,
                                egui::text::TextFormat {
                                    font_id: theme::title_font(),
                                    color: theme::TEXT,
                                    ..Default::default()
                                },
                            );
                            job.append(
                                "  — Nova Player",
                                0.0,
                                egui::text::TextFormat {
                                    font_id: egui::FontId::proportional(13.0),
                                    color: theme::DIM,
                                    ..Default::default()
                                },
                            );
                            ui.add(egui::Label::new(job).truncate());
                            ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;
                                let close_clicked = ui
                                    .scope(|ui| {
                                        ui.visuals_mut().widgets.hovered.fg_stroke.color =
                                            theme::ERROR;
                                        ui.visuals_mut().widgets.active.fg_stroke.color =
                                            theme::ERROR;
                                        ui.add(
                                            egui::Button::new(icon(theme::icons::CLOSE))
                                                .min_size(button_size),
                                        )
                                        .on_hover_text("Close")
                                        .clicked()
                                    })
                                    .inner;
                                if close_clicked {
                                    self.save_resume();
                                    self.save_settings_now();
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                }
                                let maxed = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
                                let max_icon = if maxed {
                                    theme::icons::RESTORE_WINDOW
                                } else {
                                    theme::icons::MAXIMIZE
                                };
                                if ui
                                    .add(egui::Button::new(icon(max_icon)).min_size(button_size))
                                    .on_hover_text(if maxed { "Restore" } else { "Maximize" })
                                    .clicked()
                                {
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maxed));
                                }
                                if ui
                                    .add(
                                        egui::Button::new(icon(theme::icons::MINIMIZE))
                                            .min_size(button_size),
                                    )
                                    .on_hover_text("Minimize")
                                    .clicked()
                                {
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                                }
                                ui.min_rect().min.x
                            })
                            .inner
                        })
                        .inner;
                    let title_rect = Rect::from_min_max(
                        bar.min,
                        Pos2::new((controls_right - 8.0).max(bar.min.x), bar.max.y),
                    );
                    // Drag region is measured from the button cluster; the buttons
                    // themselves stay interactive.
                    let resp = ui.interact(
                        title_rect,
                        egui::Id::unique("titlebar-drag"),
                        Sense::click_and_drag(),
                    );
                    if resp.drag_started() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }
                    if resp.double_clicked() {
                        let m = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!m));
                    }
                });

            // ================= top menu bar (VLC/MBC style) =================
            egui::Panel::top("menubar")
                .exact_size(theme::MENUBAR_H)
                .frame(
                    egui::Frame::NONE
                        .fill(theme::PANEL)
                        .inner_margin(egui::Margin {
                            left: theme::TITLEBAR_PAD_LEFT as i8,
                            right: theme::TITLEBAR_PAD_RIGHT as i8,
                            top: 1,
                            bottom: 1,
                        }),
                )
                .show(root, |ui| {
                    egui::MenuBar::new().ui(ui, |ui| {
                        ui.menu_button("Media", |ui| {
                            if ui.button("Open File…  (Ctrl+O)").clicked() {
                                self.open_dialog();
                                ui.close();
                            }
                            if ui.button("Open Folder…").clicked() {
                                self.open_folder_dialog();
                                ui.close();
                            }
                            if ui.button("Open URL…  (Ctrl+U)").clicked() {
                                self.begin_url_input();
                                ui.close();
                            }
                            if ui.button("Quit  (Q)").clicked() {
                                self.save_resume();
                                self.save_settings_now();
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                        });
                        ui.menu_button("Playback", |ui| {
                            if ui
                                .button(if self.paused {
                                    "Play  (Space)"
                                } else {
                                    "Pause  (Space)"
                                })
                                .clicked()
                            {
                                self.toggle_pause();
                                ui.close();
                            }
                            if ui.button("Stop  (S)").clicked() {
                                self.stop();
                                ui.close();
                            }
                            if ui.button("Next  (PgDn)").clicked() {
                                self.next();
                                ui.close();
                            }
                            if ui.button("Previous  (PgUp)").clicked() {
                                self.prev();
                                ui.close();
                            }
                            if ui.button("Speed ×1.1  ( ])").clicked() {
                                self.set_speed(self.speed * 1.1);
                            }
                            if ui.button("Speed ÷1.1  ([ )").clicked() {
                                self.set_speed(self.speed / 1.1);
                            }
                            if ui.button("Speed normal  ( \\ )").clicked() {
                                self.set_speed(1.0);
                            }
                        });
                        ui.menu_button("View", |ui| {
                            if ui.button("Fullscreen  (F / F11)").clicked() {
                                self.toggle_fullscreen(&ctx);
                                ui.close();
                            }
                            ui.checkbox(&mut self.show_playlist, "Playlist  (L)");
                            ui.checkbox(&mut self.show_settings, "Settings  (Ctrl+,)");
                        });
                        ui.menu_button("Settings", |ui| {
                            if ui.button("All settings…  (Ctrl+,)").clicked() {
                                self.show_settings = !self.show_settings;
                                ui.close();
                            }
                        });
                    });
                });
        }

        // ================= playlist side panel =================
        if self.show_playlist && !self.fullscreen {
            egui::Panel::right("playlist")
                .resizable(true)
                .default_size(220.0)
                .min_size(160.0)
                .frame(
                    egui::Frame::NONE
                        .fill(theme::PANEL)
                        .inner_margin(egui::Margin::same(theme::PANEL_MARGIN as i8)),
                )
                .show(root, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong("Playlist");
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .button(theme::icons::ADD)
                                .on_hover_text("Add files")
                                .clicked()
                            {
                                if let Some(files) = rfd::FileDialog::new()
                                    .add_filter("Media", player::MEDIA_EXTS)
                                    .pick_files()
                                {
                                    let cur = self.playlist.current().cloned();
                                    for f in files {
                                        self.playlist.add(f);
                                    }
                                    if let Some(c) = cur {
                                        self.playlist.retain_current(&c);
                                    }
                                }
                            }
                        });
                    });
                    ui.add_space(2.0);
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        let mut jump: Option<usize> = None;
                        let mut remove: Option<usize> = None;
                        for (i, p) in self.playlist.items.iter().enumerate() {
                            let active = i == self.playlist.index;
                            ui.horizontal(|ui| {
                                let label =
                                    RichText::new(format!("{}. {}", i + 1, player::title_of(p)));
                                // egui's selected-row fill is the accent colour; keep the label bright.
                                let label = if active {
                                    label.strong().color(theme::TEXT)
                                } else {
                                    label
                                };
                                if ui.selectable_label(active, label).clicked() {
                                    jump = Some(i);
                                }
                                if ui.small_button(theme::icons::CLOSE).clicked() {
                                    remove = Some(i);
                                }
                            });
                        }
                        if let Some(i) = jump {
                            self.play_index(i);
                        }
                        if let Some(i) = remove {
                            let was_current = i == self.playlist.index;
                            if self.playlist.remove(i).is_some() && was_current {
                                if self.playlist.current().is_some() {
                                    self.play_index(self.playlist.index);
                                } else {
                                    self.playback = None;
                                    self.texture = None;
                                }
                            }
                        }
                    });
                });
        }

        // Settings is an entire pop-out sheet, drawn last in `ui()`; the old
        // right-hand panel is gone, so the video canvas owns the full width.

        // ================= video canvas =================
        // Keep the mpv overlay out of the OSC's footprint (and out of its way in
        // fullscreen when the controls are hidden).
        let hud_band = if mpv_mode {
            // Constant for a given error state: hiding the controls must not move
            // the overlay or resize its video canvas.
            osc_reserve(self.error.is_some())
        } else {
            0.0 // native floats over the video
        };
        // sidecar subtitles are painted by Nova only for the native backend;
        // mpv renders its own subtitles into its embedded window.
        let active_cue = if self.settings.subtitles && !mpv_mode {
            self.subtitles.as_ref().and_then(|s| {
                self.playback
                    .as_ref()
                    .and_then(|p| s.active(p.position()).map(str::to_owned))
            })
        } else {
            None
        };
        let audio_only = self
            .playback
            .as_ref()
            .map(|p| !p.has_video() && p.has_audio())
            .unwrap_or(false);
        let no_media_overlay = self.playback.is_none() && !mpv_mode;
        let central = egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(VIDEO_BG))
            .show(root, |ui| {
                let rect = ui.max_rect();
                let canvas =
                    Rect::from_min_max(rect.min, Pos2::new(rect.max.x, rect.max.y - hud_band));

                if let Some(tex) = &self.texture {
                    let fit = fit_rect(canvas, tex.size_vec2());
                    ui.painter().image(
                        tex.id(),
                        fit,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                } else if audio_only {
                    let c = canvas.center();
                    ui.painter().text(
                        c - Vec2::new(0.0, 18.0),
                        egui::Align2::CENTER_CENTER,
                        theme::icons::MUSIC,
                        egui::FontId::proportional(48.0),
                        theme::ACCENT,
                    );
                    ui.painter().text(
                        c + Vec2::new(0.0, 26.0),
                        egui::Align2::CENTER_CENTER,
                        self.title.clone(),
                        egui::FontId::proportional(18.0),
                        theme::TEXT,
                    );
                } else if no_media_overlay {
                    let c = canvas.center();
                    ui.painter().text(
                        c - Vec2::new(0.0, 24.0),
                        egui::Align2::CENTER_CENTER,
                        "Nova Player",
                        egui::FontId::proportional(28.0),
                        theme::DIM,
                    );
                    ui.painter().text(
                        c + Vec2::new(0.0, 12.0),
                        egui::Align2::CENTER_CENTER,
                        "Drag & drop a file · Ctrl+O to open · or drop a folder",
                        egui::FontId::proportional(14.0),
                        theme::DIM,
                    );
                    if !self.ffmpeg_ok {
                        ui.painter().text(
                            c + Vec2::new(0.0, 44.0),
                            egui::Align2::CENTER_CENTER,
                            "⚠ ffmpeg not found on PATH",
                            egui::FontId::proportional(14.0),
                            theme::ACCENT,
                        );
                    }
                }
                if let Some(text) = &active_cue {
                    let scale = (canvas.height() / 540.0).clamp(0.75, 2.2);
                    let font =
                        egui::FontId::proportional(24.0 * self.settings.subtitle_scale * scale);
                    let galley = ui.painter().layout(
                        text.clone(),
                        font,
                        Color32::WHITE,
                        canvas.width() * 0.88,
                    );
                    let pad = Vec2::new(10.0, 5.0);
                    let pos = Pos2::new(
                        canvas.center().x - galley.size().x / 2.0,
                        // Native subtitles float over the video, but must stay
                        // above the fixed HUD band so the pill cannot hide them.
                        canvas.bottom()
                            - osc_reserve(self.error.is_some())
                            - 10.0
                            - galley.size().y,
                    );
                    let bg = Rect::from_min_size(pos - pad, galley.size() + pad * 2.0);
                    ui.painter()
                        .rect_filled(bg, 6.0, Color32::from_black_alpha(150));
                    ui.painter().galley(pos, galley, Color32::WHITE);
                }
                let resp = ui.interact(canvas, egui::Id::unique("video"), Sense::click());
                if resp.clicked() {
                    self.toggle_pause();
                }
                if resp.double_clicked() {
                    self.toggle_fullscreen(&ctx);
                }
                if resp.hovered() {
                    self.osc_last_active = Instant::now();
                }
                if ctx.input(|i| i.pointer.delta().length() > 1.0) {
                    self.osc_last_active = Instant::now();
                }
            });

        // Place mpv's video overlay exactly over the canvas. While the settings
        // pop-out is open the overlay is hidden so its topmost HWND cannot cover
        // or steal input from the pop-out; it is restored automatically next frame.
        if let (Some(child), Some(parent)) = (self.video_child, self.parent_hwnd) {
            if mpv_mode && !self.show_settings {
                let r = central.response.rect;
                let canvas = Rect::from_min_max(r.min, Pos2::new(r.max.x, r.max.y - hud_band));
                let ppp = ctx.pixels_per_point();
                crate::win32::place_video_overlay(
                    child,
                    parent,
                    (canvas.min.x * ppp).round() as i32,
                    (canvas.min.y * ppp).round() as i32,
                    (canvas.width() * ppp).round().max(1.0) as i32,
                    (canvas.height() * ppp).round().max(1.0) as i32,
                    true,
                );
            } else {
                crate::win32::hide_video_overlay(child);
            }
        }

        // ================= on-screen controls (OSC) =================
        // The playlist reserves space from the right; the settings pop-out is a
        // full-window sheet instead, so no width is reserved for it. The HUD is
        // suppressed entirely while the pop-out is open so it cannot overlap it.
        let right_panel_width = if self.show_playlist && !self.fullscreen {
            220.0
        } else {
            0.0
        };
        if osc_visible && !self.show_settings {
            self.draw_osc(&ctx, right_panel_width);
        }

        // Exactly one URL modal poll/render per frame; it draws above the OSC.
        if let Some(action) = self.url_ui.show(&ctx) {
            self.handle_url_action(action);
        }

        // Invisible frameless-edge grips, then the topmost settings sheet.
        if !self.fullscreen && !self.show_settings {
            self.draw_resize_handles(&ctx);
        }
        if self.show_settings {
            self.draw_settings_popout(&ctx);
        }

        // repaint fast only while something is actually moving
        let playing = self.playback.is_some() && !self.paused;
        // mpv state arrives asynchronously over IPC; poll the UI while it plays
        let mpv_tick = self
            .playback
            .as_ref()
            .map(Playback::is_mpv)
            .unwrap_or(false);
        let interval = if playing && mpv_tick {
            33
        } else if playing {
            16
        } else {
            100
        };
        ctx.request_repaint_after(Duration::from_millis(interval));
    }

    fn on_exit(&mut self) {
        #[allow(clippy::let_underscore_must_use)]
        let _ = self.url_ui.cancel();
        self.save_resume();
        self.save_settings_now();
        self.playback = None;
        if let Some(child) = self.video_child.take() {
            crate::win32::destroy_video_overlay(child);
        }
    }
}

impl NovaPlayer {
    /// Full-window settings pop-out. This is a modal sheet over the whole app
    /// (not a second eframe viewport): eframe 0.37's secondary viewports need a
    /// separate renderer/App and z-order sync with the topmost mpv HWND, while
    /// a sheet keeps one renderer, preserves `SettingsUi` state across close,
    /// and can hide the mpv overlay deterministically. See docs/DESIGN.md.
    fn draw_settings_popout(&mut self, ctx: &egui::Context) {
        let screen = ctx.viewport_rect();
        // Neutral dim backdrop; blocks input to the player behind the sheet.
        egui::Area::new(egui::Id::unique("settings-dim"))
            .anchor(egui::Align2::LEFT_TOP, Vec2::ZERO)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let resp = ui.allocate_rect(screen, Sense::hover());
                ui.painter().rect_filled(
                    resp.rect,
                    egui::CornerRadius::ZERO,
                    Color32::from_black_alpha(150),
                );
            });

        let inset = 24.0;
        let size = Vec2::new(
            (screen.width() - inset * 2.0).max(280.0),
            (screen.height() - inset * 2.0).max(240.0),
        );
        egui::Area::new(egui::Id::unique("settings-popout"))
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                ui.set_width(size.x);
                ui.set_height(size.y);
                egui::Frame::NONE
                    .fill(theme::PANEL_OPAQUE)
                    .corner_radius(egui::CornerRadius::same(14))
                    .stroke(Stroke::new(
                        1.0,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 36),
                    ))
                    .shadow(egui::Shadow {
                        offset: [0, 16],
                        blur: 40,
                        spread: 0,
                        color: Color32::from_black_alpha(200),
                    })
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.vertical(|ui| {
                            settings::header(ui, &mut self.show_settings);
                            let before = (
                                self.settings.volume,
                                self.settings.muted,
                                self.settings.subtitles,
                            );
                            egui::ScrollArea::vertical()
                                .id_salt("settings-popout-scroll")
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    settings::show(
                                        ui,
                                        &mut self.settings,
                                        &mut self.settings_ui,
                                        &mut self.show_settings,
                                    );
                                });
                            if self.settings_ui.dirty {
                                self.settings_ui.dirty = false;
                                self.settings_changed(); // debounced disk write
                            }
                            // Native controls apply live; mpv option edits load on next file.
                            self.volume = self.settings.volume;
                            self.muted = self.settings.muted;
                            if before
                                != (
                                    self.settings.volume,
                                    self.settings.muted,
                                    self.settings.subtitles,
                                )
                            {
                                self.volume_pending = Some(self.volume);
                                if let Some(p) = &mut self.playback {
                                    p.set_muted(self.muted);
                                    p.set_subtitles(self.settings.subtitles);
                                }
                            }
                            if self.speed != self.settings.speed {
                                self.speed = self.settings.speed.clamp(0.05, 16.0);
                                if let Some(p) = &mut self.playback {
                                    p.set_speed(self.speed);
                                }
                            }
                        });
                    });
            });
    }

    /// Invisible 7 px edge/corner grips for a frameless window. `BeginResize`
    /// maps to winit's OS drag-resize, so min-size and fullscreen rules are kept
    /// by the OS. Grips are skipped in fullscreen and while the pop-out is open.
    fn draw_resize_handles(&mut self, ctx: &egui::Context) {
        use egui::viewport::ResizeDirection as Dir;
        let screen = ctx.viewport_rect();
        let h = theme::RESIZE_HANDLE;
        let rects: [(Dir, Rect, egui::CursorIcon); 8] = [
            (
                Dir::North,
                Rect::from_min_max(screen.min, Pos2::new(screen.max.x, screen.min.y + h)),
                egui::CursorIcon::ResizeNorth,
            ),
            (
                Dir::South,
                Rect::from_min_max(Pos2::new(screen.min.x, screen.max.y - h), screen.max),
                egui::CursorIcon::ResizeSouth,
            ),
            (
                Dir::West,
                Rect::from_min_max(screen.min, Pos2::new(screen.min.x + h, screen.max.y)),
                egui::CursorIcon::ResizeWest,
            ),
            (
                Dir::East,
                Rect::from_min_max(Pos2::new(screen.max.x - h, screen.min.y), screen.max),
                egui::CursorIcon::ResizeEast,
            ),
            (
                Dir::NorthWest,
                Rect::from_min_max(screen.min, Pos2::new(screen.min.x + h, screen.min.y + h)),
                egui::CursorIcon::ResizeNwSe,
            ),
            (
                Dir::NorthEast,
                Rect::from_min_max(
                    Pos2::new(screen.max.x - h, screen.min.y),
                    Pos2::new(screen.max.x, screen.min.y + h),
                ),
                egui::CursorIcon::ResizeNeSw,
            ),
            (
                Dir::SouthWest,
                Rect::from_min_max(
                    Pos2::new(screen.min.x, screen.max.y - h),
                    Pos2::new(screen.min.x + h, screen.max.y),
                ),
                egui::CursorIcon::ResizeNeSw,
            ),
            (
                Dir::SouthEast,
                Rect::from_min_max(Pos2::new(screen.max.x - h, screen.max.y - h), screen.max),
                egui::CursorIcon::ResizeNwSe,
            ),
        ];
        // Edges first, corners later so a corner wins where they overlap. The
        // right-edge grips are dropped while the playlist is open: that panel
        // owns its own resize/scrollbar at the same pixels.
        for (dir, rect, cursor) in rects {
            if self.show_playlist && matches!(dir, Dir::East | Dir::NorthEast | Dir::SouthEast) {
                continue;
            }
            let id = egui::Id::unique("nova-resize").with(dir as u8);
            egui::Area::new(id)
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    let resp = ui.allocate_rect(rect, Sense::drag());
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(cursor);
                    }
                    if resp.drag_started() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
                    }
                });
        }
    }

    fn draw_osc(&mut self, ctx: &egui::Context, right_panel_width: f32) {
        let osc_h = osc_body_h(self.error.is_some());
        let error_msg = self.error.clone();
        let content = ctx.content_rect();
        let hud_rect = Rect::from_min_max(
            content.min,
            Pos2::new(content.max.x - right_panel_width.max(0.0), content.max.y),
        );
        let width = (hud_rect.width() - theme::PANEL_MARGIN * 4.0).clamp(240.0, 1100.0);
        let offset_x = hud_rect.center().x - content.center().x;
        egui::Area::new(egui::Id::unique("osc"))
            .anchor(
                egui::Align2::CENTER_BOTTOM,
                Vec2::new(offset_x, -theme::OSC_BOTTOM_GAP),
            )
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    // Layered monochrome frosted fill: readable over bright video.
                    .fill(theme::HUD_FILL)
                    .corner_radius(egui::CornerRadius::same(12))
                    .stroke(Stroke::new(1.0, theme::HUD_BORDER))
                    .shadow(egui::Shadow {
                        offset: [0, 6],
                        blur: 18,
                        spread: 0,
                        color: Color32::from_black_alpha(130),
                    })
                    .inner_margin(egui::Margin::symmetric(
                        theme::OSC_PAD_X as i8,
                        theme::OSC_PAD_Y as i8,
                    ))
                    .show(ui, |ui| {
                        ui.set_width(width);
                        ui.set_height(osc_h);
                        let pill = ui.max_rect();
                        let painter = ui.painter();
                        // Native only: a real two-pass-blurred video frame,
                        // linearly upscaled behind the controls. mpv's topmost
                        // overlay cannot supply pixels; it gets alpha layers only.
                        if let Some(tex) = &self.hud_blur {
                            painter.image(
                                tex.id(),
                                pill,
                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                Color32::from_white_alpha(220),
                            );
                        }
                        painter.rect_filled(
                            pill.shrink(2.0),
                            egui::CornerRadius::same(10),
                            theme::HUD_INNER,
                        );
                        let top = pill.top() + 2.0;
                        painter.line_segment(
                            [
                                Pos2::new(pill.left() + 10.0, top),
                                Pos2::new(pill.right() - 10.0, top),
                            ],
                            Stroke::new(1.0, theme::HUD_HIGHLIGHT),
                        );
                        ui.spacing_mut().item_spacing = Vec2::new(theme::OSC_ITEM_GAP, 0.0);
                        let resp =
                            ui.interact(ui.max_rect(), egui::Id::unique("osc-bg"), Sense::hover());
                        self.osc_hover = resp.hovered();

                        // Compact error line, always inside the docked bar so the
                        // mpv overlay can never cover it.
                        if let Some(err) = &error_msg {
                            ui.horizontal(|ui| {
                                let short: String = err.chars().take(110).collect();
                                let short = if short.len() < err.len() {
                                    format!("{short}…")
                                } else {
                                    short
                                };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(short).small().color(theme::ERROR),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(err);
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui
                                        .small_button(theme::icons::CLOSE)
                                        .on_hover_text("Dismiss")
                                        .clicked()
                                    {
                                        self.error = None;
                                    }
                                    if ui
                                        .small_button("Retry")
                                        .on_hover_text("Reopen the current item")
                                        .clicked()
                                    {
                                        if let Some(url) = self.retry_url.clone() {
                                            self.open_url_arg(&url);
                                        } else if let Some(path) = self.playlist.current().cloned()
                                        {
                                            self.open_file(&path);
                                        }
                                    }
                                });
                            });
                        }

                        // One compact strip: time · seek · time · transport · volume · speed · tools
                        let (dur, pos) = self
                            .playback
                            .as_ref()
                            .map(|p| (p.duration(), p.position()))
                            .unwrap_or((0.0, 0.0));
                        let shown_pos = self.scrub.unwrap_or(pos);
                        let mut seek_val = if dur > 0.0 {
                            (shown_pos / dur) as f32
                        } else {
                            0.0
                        };
                        let icon_button = |ui: &mut egui::Ui, icon: &str, tip: &str| {
                            ui.add(
                                egui::Button::new(RichText::new(icon).size(14.0))
                                    .min_size(Vec2::splat(theme::OSC_BUTTON_H)),
                            )
                            .on_hover_text(tip)
                            .clicked()
                        };
                        let small_button = |ui: &mut egui::Ui,
                                            icon: egui::WidgetText,
                                            tip: &str| {
                            ui.add(
                                egui::Button::new(icon).min_size(Vec2::splat(theme::OSC_BUTTON_H)),
                            )
                            .on_hover_text(tip)
                            .clicked()
                        };
                        let time_label = |secs: f64| {
                            egui::Label::new(
                                RichText::new(player::format_time(secs))
                                    .small()
                                    .monospace()
                                    .color(theme::DIM),
                            )
                            .truncate()
                        };
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 0.0;
                            let content = ui.available_width();
                            let transport_w = osc_transport_width();
                            // Under ~820 px the volume slider is replaced by a
                            // small popup behind the mute icon, keeping the
                            // transport group centred and time labels fixed.
                            let narrow = content < 820.0;
                            let right_w = osc_right_width()
                                - if narrow {
                                    theme::OSC_VOLUME_W + theme::OSC_ITEM_GAP
                                } else {
                                    0.0
                                };
                            let min_left =
                                theme::OSC_TIME_W * 2.0 + theme::OSC_ITEM_GAP * 2.0 + 56.0;
                            let max_left =
                                (content - right_w - transport_w - theme::OSC_GROUP_GAP * 2.0)
                                    .max(min_left);
                            let left_w = (content * 0.5
                                - (transport_w + theme::OSC_GROUP_GAP) * 0.5)
                                .clamp(min_left, max_left);
                            let seek_w =
                                left_w - theme::OSC_TIME_W * 2.0 - theme::OSC_ITEM_GAP * 2.0;
                            ui.allocate_ui_with_layout(
                                Vec2::new(left_w, theme::OSC_CONTROL_H),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = theme::OSC_ITEM_GAP;
                                    ui.add_sized(
                                        Vec2::new(theme::OSC_TIME_W, theme::OSC_SLIDER_H),
                                        time_label(shown_pos),
                                    );
                                    ui.spacing_mut().slider_width = seek_w;
                                    let r = ui.add_sized(
                                        Vec2::new(seek_w, theme::OSC_SLIDER_H),
                                        egui::Slider::new(&mut seek_val, 0.0..=1.0)
                                            .show_value(false)
                                            .trailing_fill(true),
                                    );
                                    if r.drag_started() {
                                        self.seeking = true;
                                    }
                                    if r.changed() && dur > 0.0 {
                                        self.scrub = Some(seek_val as f64 * dur);
                                    }
                                    if r.drag_stopped() {
                                        self.seeking = false;
                                        if let Some(t) = self.scrub.take() {
                                            self.seek_to(t);
                                        }
                                    }
                                    ui.add_sized(
                                        Vec2::new(theme::OSC_TIME_W, theme::OSC_SLIDER_H),
                                        time_label(dur),
                                    );
                                },
                            );
                            ui.add_space(theme::OSC_GROUP_GAP);
                            ui.allocate_ui_with_layout(
                                Vec2::new(transport_w, theme::OSC_CONTROL_H),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = theme::OSC_ITEM_GAP;
                                    if icon_button(ui, theme::icons::PREV, "Previous (PgUp)") {
                                        self.prev();
                                    }
                                    let pp = if self.paused {
                                        theme::icons::PLAY
                                    } else {
                                        theme::icons::PAUSE
                                    };
                                    // Circular primary control, monochrome.
                                    let play_clicked = ui.scope(|ui| {
                                        ui.visuals_mut().widgets.inactive.corner_radius =
                                            egui::CornerRadius::same(
                                                (theme::OSC_BUTTON_H / 2.0) as u8,
                                            );
                                        ui.visuals_mut().widgets.hovered.corner_radius =
                                            egui::CornerRadius::same(
                                                (theme::OSC_BUTTON_H / 2.0) as u8,
                                            );
                                        ui.visuals_mut().widgets.active.corner_radius =
                                            egui::CornerRadius::same(
                                                (theme::OSC_BUTTON_H / 2.0) as u8,
                                            );
                                        icon_button(ui, pp, "Play / pause (Space)")
                                    });
                                    if play_clicked.inner {
                                        self.toggle_pause();
                                    }
                                    if icon_button(ui, theme::icons::NEXT, "Next (PgDn)") {
                                        self.next();
                                    }
                                    if icon_button(ui, theme::icons::STOP, "Stop (S)") {
                                        self.stop();
                                    }
                                },
                            );
                            ui.add_space(theme::OSC_GROUP_GAP);
                            let right_cell_w =
                                (content - left_w - transport_w - theme::OSC_GROUP_GAP * 2.0)
                                    .max(right_w);
                            ui.allocate_ui_with_layout(
                                Vec2::new(right_cell_w, theme::OSC_CONTROL_H),
                                Layout::right_to_left(Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = theme::OSC_ITEM_GAP;
                                    let fs_icon = if self.fullscreen {
                                        theme::icons::RESTORE
                                    } else {
                                        theme::icons::FULLSCREEN
                                    };
                                    if small_button(ui, fs_icon.into(), "Fullscreen (F)") {
                                        self.toggle_fullscreen(ctx);
                                    }
                                    let have_subs = self.subtitles.is_some();
                                    let cc = RichText::new("CC").small().color(if !have_subs {
                                        theme::DIM
                                    } else if self.settings.subtitles {
                                        theme::ACCENT
                                    } else {
                                        theme::TEXT
                                    });
                                    if small_button(
                                        ui,
                                        cc.into(),
                                        if have_subs {
                                            "Subtitles on/off"
                                        } else {
                                            "No sidecar subtitles found"
                                        },
                                    ) {
                                        self.settings.subtitles = !self.settings.subtitles;
                                        self.save_settings_now();
                                        if let Some(p) = &mut self.playback {
                                            p.set_subtitles(self.settings.subtitles);
                                        }
                                    }
                                    if small_button(
                                        ui,
                                        theme::icons::PLAYLIST.into(),
                                        "Playlist (L)",
                                    ) {
                                        self.show_playlist = !self.show_playlist;
                                    }
                                    if small_button(
                                        ui,
                                        theme::icons::SETTINGS.into(),
                                        "Settings (Ctrl+,)",
                                    ) {
                                        self.show_settings = !self.show_settings;
                                    }
                                    ui.add_space(theme::OSC_GROUP_GAP - theme::OSC_ITEM_GAP);
                                    let cur = self.speed;
                                    let mut sp = cur;
                                    egui::ComboBox::from_id_salt("speed")
                                        .selected_text(format!("{cur:.2}×"))
                                        .width(theme::OSC_SPEED_W)
                                        .show_ui(ui, |ui| {
                                            for s in [
                                                0.25f32, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 3.0,
                                                4.0,
                                            ] {
                                                if ui
                                                    .selectable_value(&mut sp, s, format!("{s}×"))
                                                    .clicked()
                                                {
                                                    self.set_speed(s);
                                                }
                                            }
                                        });
                                    if sp != cur {
                                        self.set_speed(sp);
                                    }
                                    if !narrow {
                                        let mut v = self.volume * 100.0;
                                        ui.spacing_mut().slider_width = theme::OSC_VOLUME_W;
                                        let vol = ui.add_sized(
                                            Vec2::new(theme::OSC_VOLUME_W, theme::OSC_SLIDER_H),
                                            egui::Slider::new(&mut v, 0.0..=100.0)
                                                .show_value(false)
                                                .trailing_fill(true),
                                        );
                                        if vol
                                            .on_hover_text(format!(
                                                "Volume {:.0}%",
                                                self.volume * 100.0
                                            ))
                                            .changed()
                                        {
                                            self.set_volume(v / 100.0);
                                        }
                                    }
                                    let mute_icon = if self.muted || self.volume == 0.0 {
                                        theme::icons::MUTE
                                    } else {
                                        theme::icons::VOLUME
                                    };
                                    let mute_tip = if narrow {
                                        "Volume / mute (M)"
                                    } else {
                                        "Mute (M)"
                                    };
                                    if small_button(ui, mute_icon.into(), mute_tip) {
                                        if narrow {
                                            self.volume_popup = !self.volume_popup;
                                        } else {
                                            self.set_muted(!self.muted);
                                        }
                                    }
                                },
                            );
                        });
                    });
            });
        if self.volume_popup {
            let mut close = false;
            egui::Window::new("Volume")
                .id(egui::Id::unique("nova-volume-popup"))
                .resizable(false)
                .collapsible(false)
                .anchor(egui::Align2::CENTER_BOTTOM, Vec2::new(0.0, -74.0))
                .show(ctx, |ui| {
                    let mut v = self.volume * 100.0;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().slider_width = 120.0;
                        if ui
                            .add(egui::Slider::new(&mut v, 0.0..=100.0).text(""))
                            .changed()
                        {
                            self.set_volume(v / 100.0);
                        }
                        if ui.checkbox(&mut self.muted, "Mute").changed() {
                            if let Some(p) = &mut self.playback {
                                p.set_muted(self.muted);
                            }
                            self.settings.muted = self.muted;
                            self.settings_changed();
                        }
                    });
                    close = ui.button("Close").clicked();
                });
            if close {
                self.volume_popup = false;
            }
        }
    }
}

/// If settings.rs preserved a corrupt file on this startup, show that fact once.
fn settings_backup_notice() -> Option<String> {
    let dir = std::env::var_os("APPDATA").map(std::path::PathBuf::from)?;
    let dir = dir.join("nova-player");
    let newest = std::fs::read_dir(&dir)
        .ok()?
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("settings.json.bad")
        })
        .filter_map(|e| e.metadata().ok()?.modified().ok().map(|t| (t, e.path())))
        .max_by_key(|(t, _)| *t)?;
    let fresh = std::time::SystemTime::now()
        .duration_since(newest.0)
        .is_ok_and(|age| age < Duration::from_secs(120));
    fresh.then(|| {
        format!(
            "Settings were invalid; defaults loaded. Backup: {}",
            newest.1.display()
        )
    })
}

/// Genuine (not alpha-only) backdrop for the native HUD: a heavily downsampled
/// copy of the current decoded frame, then a separable box blur in both
/// directions so it reads as frosted glass rather than blocky averages. Kept
/// tiny (48 px wide) and rate-limited so the UI thread stays responsive.
fn blurred_hud_image(frame: &engine::VideoFrame) -> egui::ColorImage {
    let w = frame.width.max(1) as usize;
    let h = frame.height.max(1) as usize;
    let tw = 48usize.min(w);
    let th = ((h as f32 / w as f32) * tw as f32).round().clamp(1.0, 36.0) as usize;
    let mut small = vec![[0u8; 4]; tw * th];
    for y in 0..th {
        let y0 = y * h / th;
        let y1 = ((y + 1) * h / th).max(y0 + 1);
        for x in 0..tw {
            let x0 = x * w / tw;
            let x1 = ((x + 1) * w / tw).max(x0 + 1);
            let mut sum = [0u32; 4];
            let mut count = 0u32;
            for yy in (y0..y1).step_by(2) {
                for xx in (x0..x1).step_by(2) {
                    let i = (yy * w + xx) * 4;
                    if i + 3 >= frame.rgba.len() {
                        continue;
                    }
                    for c in 0..4 {
                        sum[c] += frame.rgba[i + c] as u32;
                    }
                    count += 1;
                }
            }
            let out = &mut small[y * tw + x];
            for c in 0..4 {
                out[c] = sum[c].checked_div(count).unwrap_or(0) as u8;
            }
            out[3] = 255;
        }
    }

    // Two separable passes at the reduced resolution = heavy blur for ~0.2 ms.
    let radius = 3isize;
    let span = 2 * radius as u32 + 1;
    let mut horiz = vec![[0u8; 4]; tw * th];
    for y in 0..th {
        for x in 0..tw {
            let mut sum = [0u32; 4];
            for dx in -radius..=radius {
                let xx = (x as isize + dx).clamp(0, tw as isize - 1) as usize;
                let p = small[y * tw + xx];
                for c in 0..4 {
                    sum[c] += p[c] as u32;
                }
            }
            for c in 0..4 {
                horiz[y * tw + x][c] = (sum[c] / span) as u8;
            }
        }
    }
    let mut pixels = vec![[0u8; 4]; tw * th];
    for y in 0..th {
        for x in 0..tw {
            let mut sum = [0u32; 4];
            for dy in -radius..=radius {
                let yy = (y as isize + dy).clamp(0, th as isize - 1) as usize;
                let p = horiz[yy * tw + x];
                for c in 0..4 {
                    sum[c] += p[c] as u32;
                }
            }
            let out = &mut pixels[y * tw + x];
            for c in 0..4 {
                out[c] = (sum[c] / span) as u8;
            }
            out[3] = 255;
        }
    }
    let rgba: Vec<u8> = pixels.iter().flat_map(|p| p.iter().copied()).collect();
    egui::ColorImage::from_rgba_unmultiplied([tw, th], &rgba)
}

fn fit_rect(area: Rect, content: Vec2) -> Rect {
    if content.x <= 0.0 || content.y <= 0.0 || area.width() <= 0.0 || area.height() <= 0.0 {
        return area;
    }
    let scale = (area.width() / content.x).min(area.height() / content.y);
    Rect::from_center_size(area.center(), content * scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_mpv_args_partition_keeps_exact_selection_last_and_url_free() {
        let settings = Settings {
            ytdlp_path: std::env::current_exe()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            ytdlp_cookies_from_browser: "firefox".into(),
            ..Settings::default()
        };
        let request = UrlPlaybackRequest {
            backend: BackendKind::Mpv,
            url: "https://example.com/watch?v=abc".into(),
            http_headers: None,
            mpv_args: vec!["--ytdl-format=720".into(), "--vid=no".into()],
            audio_only: true,
            title: "Title".into(),
            duration: Some(12.0),
            format_id: "720".into(),
            height: Some(720),
            resolution: "720p".into(),
        };
        let args = NovaPlayer::url_mpv_args_from(&settings, &request).unwrap();
        assert_eq!(args.first().map(String::as_str), Some("--ytdl=yes"));
        assert!(args
            .iter()
            .any(|arg| arg.starts_with("--script-opts=ytdl_hook-ytdl_path=")));
        assert!(args
            .iter()
            .any(|arg| arg.contains("cookies-from-browser=firefox")));
        assert!(args
            .iter()
            .any(|arg| arg == "--ytdl-raw-options-append=no-playlist="));
        assert_eq!(&args[args.len() - 2..], ["--ytdl-format=720", "--vid=no"]);
        assert!(!args.iter().any(|arg| arg.contains("example.com")));
        assert!(!args.iter().any(|arg| arg == "--"));
    }

    #[test]
    fn key_forwarding_requires_opt_in_mpv_and_unblocked_ui() {
        assert!(!forwarding_guard(false, true, false));
        assert!(!forwarding_guard(true, false, false));
        assert!(!forwarding_guard(true, true, true));
        assert!(forwarding_guard(true, true, false));
    }

    #[test]
    fn native_hud_blur_is_heavy_and_opaque() {
        let (w, h) = (64u32, 64u32);
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let v = if x < w / 2 { 0 } else { 255 };
                rgba[i] = v;
                rgba[i + 1] = v;
                rgba[i + 2] = v;
                rgba[i + 3] = 255;
            }
        }
        let frame = engine::VideoFrame {
            width: w,
            height: h,
            rgba,
        };
        let img = blurred_hud_image(&frame);
        assert_eq!(img.width(), 48);
        assert!(img.pixels.iter().all(|p| p.a() == 255));
        // A hard black/white edge must become a gradient of intermediate values.
        let row = img.height() / 2;
        let values: Vec<u8> = (0..img.width())
            .map(|x| img.pixels[row * img.width() + x].r())
            .collect();
        assert!(values.iter().any(|&v| v > 10 && v < 245));
    }

    #[test]
    fn titlebar_geometry_leaves_room_for_edge_grips() {
        const {
            assert!(theme::TITLEBAR_H >= 35.0 && theme::TITLEBAR_H <= 42.0);
            assert!(theme::TITLEBAR_BUTTON_W >= 34.0 && theme::TITLEBAR_BUTTON_H >= 28.0);
            assert!(theme::TITLEBAR_PAD_TOP >= theme::RESIZE_HANDLE);
            assert!(theme::RESIZE_HANDLE >= 6.0 && theme::RESIZE_HANDLE <= 8.0);
        }
    }

    #[test]
    fn osc_is_a_single_compact_strip() {
        // 30 body + 2*8 padding + 12 bottom gap + 2 DWM slack.
        assert_eq!(osc_reserve(false), 60.0);
        assert_eq!(osc_reserve(true), 84.0);
        assert!(osc_reserve(true) > osc_reserve(false));
        // Transport is centred; a 640px window still leaves a usable seek slider.
        assert_eq!(osc_transport_width(), 116.0);
        assert_eq!(osc_right_width(), 274.0);
        let content = 640.0 - theme::PANEL_MARGIN * 4.0;
        let min_left = theme::OSC_TIME_W * 2.0 + theme::OSC_ITEM_GAP * 2.0 + 56.0;
        let max_left =
            (content - osc_right_width() - osc_transport_width() - theme::OSC_GROUP_GAP * 2.0)
                .max(min_left);
        let left_w = (content * 0.5 - (osc_transport_width() + theme::OSC_GROUP_GAP) * 0.5)
            .clamp(min_left, max_left);
        assert!(left_w - theme::OSC_TIME_W * 2.0 - theme::OSC_ITEM_GAP * 2.0 >= 56.0);
    }
}

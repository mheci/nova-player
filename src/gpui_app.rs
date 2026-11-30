//! GPUI front-end.
//!
//! Native Windows titlebar (no custom-drawn caption), native window controls,
//! GPU-rendered video via `RenderImage`, and a compact solid HUD.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    div, img, point, prelude::*, px, relative, rgb, rgba, size, App, Application, Bounds,
    ClickEvent, Context, FocusHandle, Focusable, FontWeight, ImageSource, KeyDownEvent,
    MouseButton, MouseDownEvent, ObjectFit, Render, RenderImage, SharedString, TitlebarOptions,
    Window, WindowBackgroundAppearance, WindowBounds, WindowOptions,
};
use image::Frame;
use smallvec::SmallVec;
use windows::Win32::Foundation::HWND;

use crate::engine::{Engine, EngineConfig, VideoFrame};
use crate::player;
use crate::settings::Settings;
use crate::subs;
use crate::torrent::{self, TorrentServer, TorrentStream};

const SURFACE: u32 = 0x151518;
const BORDER: u32 = 0x2a2a32;
const TEXT: u32 = 0xe8e8ec;
const MUTED: u32 = 0x8b8b95;
const ACCENT: u32 = 0x7aa2ff;
const ICON_FONT: &str = "Segoe Fluent Icons";

const ICON_PLAY: &str = "\u{e768}";
const ICON_PAUSE: &str = "\u{e769}";
const ICON_PREV: &str = "\u{e892}";
const ICON_NEXT: &str = "\u{e893}";
const ICON_VOLUME: &str = "\u{e767}";
const ICON_MUTE: &str = "\u{e74f}";
const ICON_FULLSCREEN: &str = "\u{e740}";
const ICON_SETTINGS: &str = "\u{e713}";
const ICON_OPEN: &str = "\u{e8e5}";
const ICON_DOWNLOAD: &str = "\u{e896}";
const ICON_QUEUE: &str = "\u{e8fd}";
const ICON_CLOSE: &str = "\u{e711}";
const ICON_POWER: &str = "\u{e7e8}";
const ICON_KEYBOARD: &str = "\u{e765}";
const ICON_CHEVRON: &str = "\u{e76c}";
const ICON_DELETE: &str = "\u{e74d}";
const ICON_RESET: &str = "\u{e72c}";
const ICON_CHECK: &str = "\u{e73e}";
const ICON_MINUS: &str = "\u{e738}";
const ICON_PLUS: &str = "\u{e710}";
const ICON_BLANK: &str = "";

const HUD_MAX_W: f32 = 820.0;
const HUD_MARGIN: f32 = 24.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuId {
    Media,
    Playback,
    View,
    Help,
}

pub struct GpuiPlayer {
    engine: Option<Engine>,
    settings: Settings,
    image: Option<Arc<RenderImage>>,
    video_size: Option<(f32, f32)>,
    subtitles: Option<subs::Subtitles>,
    title: SharedString,
    paused: bool,
    error: Option<SharedString>,
    show_settings: bool,
    focus: FocusHandle,
    focused_once: bool,
    seek_drag: bool,
    seek_preview: Option<f32>,
    last_geometry: Option<[i32; 4]>,
    last_geometry_save: Instant,
    last_session_save: Instant,
    last_window_title: String,
    hwnd: Option<HWND>,
    placed: bool,
    playlist: Vec<PathBuf>,
    playlist_index: usize,
    torrent_server: Option<TorrentServer>,
    torrent_rx: Option<Receiver<Result<TorrentStream, String>>>,
    torrent_status: Option<SharedString>,
    open_menu: Option<MenuId>,
    show_queue: bool,
    show_help: bool,
    notice: Option<SharedString>,
    volume_drag: bool,
}

impl Focusable for GpuiPlayer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl GpuiPlayer {
    pub fn new(cx: &mut Context<Self>, settings: Settings) -> Self {
        let mut this = Self {
            engine: None,
            settings,
            image: None,
            video_size: None,
            subtitles: None,
            title: "Nova Player".into(),
            paused: false,
            error: None,
            show_settings: false,
            focus: cx.focus_handle(),
            focused_once: false,
            seek_drag: false,
            seek_preview: None,
            last_geometry: None,
            last_geometry_save: Instant::now(),
            last_session_save: Instant::now(),
            last_window_title: String::new(),
            hwnd: None,
            placed: false,
            playlist: Vec::new(),
            playlist_index: 0,
            torrent_server: None,
            torrent_rx: None,
            torrent_status: None,
            open_menu: None,
            show_queue: false,
            show_help: false,
            notice: None,
            volume_drag: false,
        };
        // Command-line and Explorer "Open with" arguments: expand local M3U
        // playlists, keep magnets and URLs, and treat unreadable playlists as
        // media (a local HLS .m3u8 is a stream, not a queue).
        let mut queue = Vec::new();
        for arg in std::env::args().skip(1) {
            let path = PathBuf::from(&arg);
            if path.is_file() && player::is_playlist(&path) {
                match player::parse_m3u(&path) {
                    Ok(items) => queue.extend(items),
                    Err(_) => queue.push(path),
                }
            } else {
                queue.push(path);
            }
        }
        if !queue.is_empty() {
            this.playlist = queue;
            this.playlist_index = 0;
            this.open_playlist_item(0);
        } else {
            this.restore_session();
        }
        this
    }

    fn restore_session(&mut self) {
        if !self.settings.remember_position || self.settings.last_playlist.is_empty() {
            return;
        }
        self.playlist = self
            .settings
            .last_playlist
            .iter()
            .map(PathBuf::from)
            .collect();
        let index = restore_index(
            self.playlist.len(),
            self.settings.last_playlist_index,
            |i| session_entry_available(&self.playlist[i]),
        );
        // There is no outgoing item to remember at restore time, but the chosen
        // index must be in place before any save: remember_current keys the
        // session by playlist_index.
        self.playlist_index = index;
        self.remember_current();
        self.play_playlist_item(index);
    }

    fn open_playlist_item(&mut self, index: usize) {
        // Save the outgoing item before the index or playlist changes;
        // `remember_current` keys positions by the playlist entry.
        self.remember_current();
        self.cancel_torrent_fetch();
        self.play_playlist_item(index);
    }

    fn cancel_torrent_fetch(&mut self) {
        if self.torrent_rx.take().is_some() {
            self.torrent_status = None;
        }
    }

    /// Open a queue entry without saving the outgoing item. Used after a new
    /// queue has already replaced the old one in `open_requested`.
    fn play_playlist_item(&mut self, index: usize) {
        let Some(path) = self.playlist.get(index).cloned() else {
            return;
        };
        self.playlist_index = index;
        let text = path.to_string_lossy().into_owned();
        if text.starts_with("magnet:") {
            self.start_magnet(text);
        } else {
            self.open_media(&path);
        }
    }

    /// A user-opened file, magnet or playlist (dialog, drop, association).
    fn open_requested(&mut self, path: &Path) {
        self.remember_current();
        self.cancel_torrent_fetch();
        let text = path.to_string_lossy().into_owned();
        if text.starts_with("magnet:") {
            self.playlist = vec![path.to_owned()];
            self.playlist_index = 0;
            self.start_magnet(text);
            return;
        }
        if path.is_file() && player::is_playlist(path) {
            match player::parse_m3u(path) {
                Ok(items) => {
                    self.playlist = items;
                    self.playlist_index = 0;
                    self.play_playlist_item(0);
                }
                Err(err) if err.starts_with("HLS") => {
                    self.playlist = vec![path.to_owned()];
                    self.playlist_index = 0;
                    self.open_media(path);
                }
                Err(err) => self.error = Some(err.into()),
            }
            return;
        }
        self.playlist = vec![path.to_owned()];
        self.playlist_index = 0;
        self.open_media(path);
    }

    fn open_media(&mut self, path: &Path) {
        self.open_media_titled(path, entry_label(path));
    }

    fn open_media_titled(&mut self, path: &Path, title: String) {
        self.engine = None;
        self.image = None;
        self.subtitles = None;
        let cfg = EngineConfig {
            hwdec: self.settings.hwdec,
            ..Default::default()
        };
        self.seek_preview = None;
        match Engine::open(path, cfg) {
            Ok(mut engine) => {
                let key = self
                    .playlist
                    .get(self.playlist_index)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.to_string_lossy().into_owned());
                let speed = self
                    .settings
                    .resume_speeds
                    .get(&key)
                    .copied()
                    .unwrap_or(self.settings.speed)
                    .clamp(0.05, 16.0);
                // Apply the per-file speed before the engine settings so this
                // does not spawn a second decoder generation.
                self.settings.speed = speed;
                self.settings.apply_to_engine(&mut engine);
                if self.settings.remember_position {
                    if let Some(pos) = self.settings.resume_positions.get(&key).copied() {
                        if pos > 5.0
                            && (engine.info.duration <= 0.0 || pos < engine.info.duration - 5.0)
                        {
                            engine.seek(pos);
                        }
                    }
                }
                self.subtitles = subs::load_for(path);
                self.title = title.into();
                self.paused = false;
                self.error = None;
                self.engine = Some(engine);
                self.remember_current();
            }
            Err(err) => self.error = Some(err.into()),
        }
    }

    fn open_file(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter("Media and playlists", player::MEDIA_EXTS)
            .pick_file()
        {
            self.open_requested(&path);
            cx.notify();
        }
    }

    fn open_clipboard_magnet(&mut self, cx: &mut Context<Self>) {
        match crate::win32::clipboard_text() {
            Some(text) if text.trim().starts_with("magnet:") => {
                let magnet = text.trim().to_owned();
                self.remember_current();
                self.playlist = vec![PathBuf::from(&magnet)];
                self.playlist_index = 0;
                self.start_magnet(magnet);
            }
            Some(_) => {
                self.error = Some("Clipboard does not contain a magnet link".into());
            }
            None => self.error = Some("Clipboard is empty".into()),
        }
        cx.notify();
    }

    /// Metadata resolution runs on a worker; the render loop polls it so a
    /// slow swarm cannot freeze the window.
    fn start_magnet(&mut self, magnet: String) {
        // Stop the outgoing media before the queue entry becomes the magnet.
        // Otherwise periodic position saves would key the old playback
        // position under the new magnet.
        self.engine = None;
        self.image = None;
        self.subtitles = None;
        self.paused = false;
        self.error = None;
        self.torrent_status = Some("Fetching torrent metadata...".into());
        if self.torrent_server.is_none() {
            match TorrentServer::start() {
                Ok(server) => self.torrent_server = Some(server),
                Err(err) => {
                    self.torrent_status = None;
                    self.error = Some(err.into());
                    return;
                }
            }
        }
        let Some(server) = &self.torrent_server else {
            return;
        };
        let port = server.port();
        let (tx, rx) = std::sync::mpsc::channel();
        self.torrent_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(torrent::add_magnet(port, &magnet));
        });
    }

    fn poll_torrent(&mut self, window: &mut Window) {
        let received = self.torrent_rx.as_ref().map(|rx| rx.try_recv());
        match received {
            Some(Ok(Ok(stream))) => {
                self.torrent_rx = None;
                self.torrent_status = None;
                self.open_media_titled(Path::new(&stream.url), stream.title);
            }
            Some(Ok(Err(err))) => {
                self.torrent_rx = None;
                self.torrent_status = None;
                self.error = Some(err.into());
            }
            Some(Err(TryRecvError::Empty)) => window.request_animation_frame(),
            Some(Err(TryRecvError::Disconnected)) => {
                self.torrent_rx = None;
                self.torrent_status = None;
                self.error = Some("torrent worker stopped".into());
            }
            None => {}
        }
    }

    fn remember_current(&mut self) {
        if let Some(engine) = &self.engine {
            if let Some(path) = self.playlist.get(self.playlist_index) {
                let key = path.to_string_lossy().into_owned();
                let pos = engine.position();
                let duration = engine.info.duration;
                if self.settings.remember_position
                    && pos > 5.0
                    && (duration <= 0.0 || pos < duration - 5.0)
                {
                    self.settings.resume_positions.insert(key.clone(), pos);
                } else if pos > 0.0 && duration > 0.0 && pos >= duration - 5.0 {
                    self.settings.resume_positions.remove(&key);
                }
                self.settings.resume_speeds.insert(key, engine.speed);
            }
        }
        if self.settings.remember_position {
            self.settings.last_playlist = self
                .playlist
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            self.settings.last_playlist_index = self.playlist_index;
        }
        self.settings.save();
        self.last_session_save = Instant::now();
    }

    /// Natural end-of-file advance: stop at the last queue item instead of
    /// looping the whole queue.
    fn advance_next(&mut self, cx: &mut Context<Self>) {
        if self.playlist_index + 1 < self.playlist.len() {
            self.open_playlist_item(self.playlist_index + 1);
            cx.notify();
        } else if !self.paused {
            self.paused = true;
            if let Some(engine) = &mut self.engine {
                engine.set_paused(true);
            }
            self.remember_current();
            cx.notify();
        }
    }

    fn next_media(&mut self, cx: &mut Context<Self>) {
        if self.playlist.len() > 1 {
            let next = (self.playlist_index + 1) % self.playlist.len();
            self.open_playlist_item(next);
            cx.notify();
        } else {
            self.seek_by(5.0, cx);
        }
    }

    fn prev_media(&mut self, cx: &mut Context<Self>) {
        if self.playlist.len() > 1 {
            let prev = (self.playlist_index + self.playlist.len() - 1) % self.playlist.len();
            self.open_playlist_item(prev);
            cx.notify();
        } else {
            self.seek_by(-5.0, cx);
        }
    }

    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        let resuming_at_end = self.paused
            && self
                .engine
                .as_ref()
                .map(|engine| engine.eof_reached())
                .unwrap_or(false);
        if resuming_at_end {
            if let Some(engine) = &mut self.engine {
                engine.seek(0.0);
            }
            self.paused = false;
        } else {
            self.paused = !self.paused;
        }
        if let Some(engine) = &mut self.engine {
            engine.set_paused(self.paused);
        }
        self.remember_current();
        cx.notify();
    }

    fn seek_by(&mut self, delta: f64, cx: &mut Context<Self>) {
        if let Some(engine) = &mut self.engine {
            let at = engine.position() + delta;
            engine.seek(at.clamp(0.0, engine.info.duration.max(0.0)));
            cx.notify();
        }
    }

    fn seek_fraction(&mut self, fraction: f64, cx: &mut Context<Self>) {
        if let Some(engine) = &mut self.engine {
            let at = fraction.clamp(0.0, 1.0) * engine.info.duration.max(0.0);
            engine.seek(at);
            cx.notify();
        }
    }

    fn seek_click(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.seek_drag = true;
        if self
            .engine
            .as_ref()
            .map(|e| e.info.duration <= 0.0)
            .unwrap_or(true)
        {
            return;
        }
        let width = f32::from(window.bounds().size.width);
        let (seek_left, seek_width) = seek_metrics(width);
        let fraction = ((f32::from(event.position.x) - seek_left) / seek_width).clamp(0.0, 1.0);
        self.seek_preview = Some(fraction);
        cx.notify();
    }

    fn seek_drag_move(
        &mut self,
        event: &gpui::MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.seek_drag {
            return;
        }
        let width = f32::from(window.bounds().size.width);
        let (seek_left, seek_width) = seek_metrics(width);
        let fraction = ((f32::from(event.position.x) - seek_left) / seek_width).clamp(0.0, 1.0);
        self.seek_preview = Some(fraction);
        cx.notify();
    }

    fn seek_end(&mut self, _: &gpui::MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.seek_drag = false;
        if let Some(fraction) = self.seek_preview.take() {
            self.seek_fraction(fraction as f64, cx);
            self.remember_current();
        }
    }

    fn volume_click(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.volume_drag = true;
        self.set_volume_at(event.position.x.into(), window, cx);
    }

    fn volume_drag_move(
        &mut self,
        event: &gpui::MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.volume_drag {
            self.set_volume_at(event.position.x.into(), window, cx);
        }
    }

    fn volume_end(&mut self, _: &gpui::MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.volume_drag {
            self.volume_drag = false;
            self.settings.save();
            cx.notify();
        }
    }

    fn set_volume_at(&mut self, x: f32, window: &Window, cx: &mut Context<Self>) {
        let width = f32::from(window.bounds().size.width);
        let (left, track) = volume_metrics(width);
        let volume = ((x - left) / track).clamp(0.0, 1.0);
        self.settings.volume = volume;
        if volume > 0.0 && self.settings.muted {
            self.settings.muted = false;
            if let Some(engine) = &mut self.engine {
                engine.set_muted(false);
            }
        }
        if let Some(engine) = &mut self.engine {
            engine.set_volume(volume);
        }
        cx.notify();
    }

    fn set_volume(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.settings.volume = (self.settings.volume + delta).clamp(0.0, 1.0);
        if let Some(engine) = &mut self.engine {
            engine.set_volume(self.settings.volume);
        }
        self.settings.save();
        cx.notify();
    }

    fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        self.settings.muted = !self.settings.muted;
        if let Some(engine) = &mut self.engine {
            engine.set_muted(self.settings.muted);
        }
        self.settings.save();
        cx.notify();
    }

    fn cycle_speed(&mut self, cx: &mut Context<Self>) {
        let next = match self.settings.speed {
            s if s < 0.75 => 0.75,
            s if s < 1.0 => 1.0,
            s if s < 1.25 => 1.25,
            s if s < 1.5 => 1.5,
            s if s < 2.0 => 2.0,
            s if s < 3.0 => 3.0,
            _ => 0.5,
        };
        self.set_speed_value(next, cx);
    }

    fn handle_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        match key {
            "space" | "p" | "k" => self.toggle_play(cx),
            "left" => self.seek_by(
                if event.keystroke.modifiers.shift {
                    -1.0
                } else {
                    -5.0
                },
                cx,
            ),
            "right" => self.seek_by(
                if event.keystroke.modifiers.shift {
                    1.0
                } else {
                    5.0
                },
                cx,
            ),
            "up" => self.set_volume(0.05, cx),
            "down" => self.set_volume(-0.05, cx),
            "m" => self.toggle_mute(cx),
            "n" | "pagedown" => self.next_media(cx),
            "b" | "pageup" => self.prev_media(cx),
            "t" => self.open_clipboard_magnet(cx),
            "l" => self.show_queue = !self.show_queue,
            "?" => {
                self.show_help = true;
                self.show_settings = false;
            }
            "[" => self.nudge_speed(1.0 / 1.1, cx),
            "]" => self.nudge_speed(1.1, cx),
            "\\" => self.set_speed_value(1.0, cx),
            "f" | "f11" => window.toggle_fullscreen(),
            "q" => {
                self.remember_current();
                cx.quit();
            }
            "o" => self.open_file(window, cx),
            "s" if event.keystroke.modifiers.control => {
                self.show_settings = true;
                self.show_help = false;
            }
            "escape" => {
                self.show_settings = false;
                self.show_help = false;
                self.show_queue = false;
                self.open_menu = None;
            }
            _ => {}
        }
        cx.notify();
    }

    fn video_element(&self, available: (f32, f32)) -> gpui::AnyElement {
        if let (Some(image), Some((video_w, video_h))) = (&self.image, self.video_size) {
            let scale = (available.0 / video_w).min(available.1 / video_h).max(0.01);
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    img(ImageSource::Render(image.clone()))
                        .object_fit(ObjectFit::Fill)
                        .w(px(video_w * scale))
                        .h(px(video_h * scale)),
                )
                .into_any_element();
        }
        div().size_full().bg(rgb(0x000000)).into_any_element()
    }

    fn menu_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .right(px(0.0))
            .h(px(38.0))
            .flex()
            .items_center()
            .gap(px(2.0))
            .px(px(10.0))
            .bg(rgb(SURFACE))
            .border_b_1()
            .border_color(rgb(BORDER))
            .id("menu-bar")
            .occlude()
            .child(self.menu_root(MenuId::Media, "Media", cx))
            .child(self.menu_root(MenuId::Playback, "Playback", cx))
            .child(self.menu_root(MenuId::View, "View", cx))
            .child(self.menu_root(MenuId::Help, "Help", cx))
            .child(div().flex_1())
            .child(
                div()
                    .max_w(px(540.0))
                    .overflow_hidden()
                    .text_size(px(12.0))
                    .text_color(rgb(MUTED))
                    .child(self.title.to_string()),
            )
            .when(self.playlist.len() > 1, |this| {
                this.child(
                    div()
                        .ml(px(10.0))
                        .px(px(8.0))
                        .h(px(20.0))
                        .rounded_full()
                        .bg(rgb(0x1d1d24))
                        .flex()
                        .items_center()
                        .text_size(px(10.0))
                        .text_color(rgb(MUTED))
                        .child(format!(
                            "{} / {}",
                            self.playlist_index + 1,
                            self.playlist.len()
                        )),
                )
            })
    }

    fn menu_root(
        &self,
        menu: MenuId,
        label: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let open = self.open_menu == Some(menu);
        div()
            .relative()
            .child(
                div()
                    .id(label)
                    .h(px(26.0))
                    .px(px(10.0))
                    .rounded_md()
                    .flex()
                    .items_center()
                    .text_size(px(12.5))
                    .text_color(if open { rgb(TEXT) } else { rgb(0xc6c6cd) })
                    .bg(if open { rgb(0x26262e) } else { rgb(SURFACE) })
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(0x222229)).text_color(rgb(TEXT)))
                    .child(label)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.open_menu = if this.open_menu == Some(menu) {
                            None
                        } else {
                            Some(menu)
                        };
                        cx.notify();
                    }))
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        // Native menu-bar behavior: once a menu is open,
                        // hovering a sibling switches to that menu.
                        if *hovered {
                            let next = hover_switch(this.open_menu, menu);
                            if next != this.open_menu {
                                this.open_menu = next;
                                cx.notify();
                            }
                        }
                    })),
            )
            .when(open, |this| this.child(self.menu_dropdown(menu, cx)))
    }

    fn menu_dropdown(&self, menu: MenuId, cx: &mut Context<Self>) -> impl IntoElement {
        let mut panel = div()
            .absolute()
            .top(px(30.0))
            .left(px(0.0))
            .w(px(252.0))
            .py(px(6.0))
            .bg(rgb(0x1a1a20))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_lg()
            .shadow_lg()
            .flex()
            .flex_col()
            .occlude();

        match menu {
            MenuId::Media => {
                panel = panel
                    .child(self.menu_item(
                        "mi-open",
                        ICON_OPEN,
                        "Open file or playlist...",
                        "Ctrl+O",
                        cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.open_file(window, cx);
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-magnet",
                        ICON_DOWNLOAD,
                        "Open magnet from clipboard",
                        "T",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.open_clipboard_magnet(cx);
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(menu_separator())
                    .child(self.menu_item(
                        "mi-quit",
                        ICON_POWER,
                        "Quit",
                        "Q",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.remember_current();
                            cx.quit();
                        }),
                    ));
            }
            MenuId::Playback => {
                let (play_icon, play_label) = if self.paused {
                    (ICON_PLAY, "Play")
                } else {
                    (ICON_PAUSE, "Pause")
                };
                panel = panel
                    .child(self.menu_item(
                        "mi-play",
                        play_icon,
                        play_label,
                        "Space",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.toggle_play(cx);
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-prev",
                        ICON_PREV,
                        "Previous item",
                        "B",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.prev_media(cx);
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-next",
                        ICON_NEXT,
                        "Next item",
                        "N",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.next_media(cx);
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(menu_separator())
                    .child(self.menu_item(
                        "mi-slower",
                        ICON_MINUS,
                        "Slower",
                        "[",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.nudge_speed(1.0 / 1.1, cx);
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-faster",
                        ICON_PLUS,
                        "Faster",
                        "]",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.nudge_speed(1.1, cx);
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-normal-speed",
                        ICON_RESET,
                        "Normal speed",
                        "\\",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.set_speed_value(1.0, cx);
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(menu_separator())
                    .child(self.menu_item(
                        "mi-loop",
                        if self.settings.loop_file {
                            ICON_CHECK
                        } else {
                            ICON_BLANK
                        },
                        "Loop file",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.settings.loop_file = !this.settings.loop_file;
                            if let Some(engine) = &mut this.engine {
                                engine.loop_file = this.settings.loop_file;
                            }
                            this.settings.save();
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ));
            }
            MenuId::View => {
                panel = panel
                    .child(self.menu_item(
                        "mi-queue",
                        if self.show_queue {
                            ICON_CHECK
                        } else {
                            ICON_BLANK
                        },
                        "Queue",
                        "L",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.show_queue = !this.show_queue;
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-settings",
                        ICON_SETTINGS,
                        "Settings",
                        "Ctrl+S",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.show_settings = true;
                            this.show_help = false;
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-fullscreen",
                        ICON_FULLSCREEN,
                        "Fullscreen",
                        "F11",
                        cx.listener(|this, _: &ClickEvent, window, cx| {
                            window.toggle_fullscreen();
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ));
            }
            MenuId::Help => {
                panel = panel.child(self.menu_item(
                    "mi-help",
                    ICON_KEYBOARD,
                    "Keyboard shortcuts",
                    "?",
                    cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.show_help = true;
                        this.show_settings = false;
                        this.open_menu = None;
                        cx.notify();
                    }),
                ));
            }
        }
        panel
    }

    fn menu_item(
        &self,
        id: &'static str,
        icon: &'static str,
        label: impl Into<gpui::SharedString>,
        shortcut: &'static str,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        let label = label.into();
        div()
            .id(id)
            .h(px(30.0))
            .mx(px(4.0))
            .px(px(8.0))
            .rounded_md()
            .flex()
            .items_center()
            .gap(px(9.0))
            .text_size(px(12.5))
            .text_color(rgb(TEXT))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(0x292931)))
            .child(
                div()
                    .w(px(16.0))
                    .font_family(ICON_FONT)
                    .text_size(px(13.0))
                    .text_color(rgb(0xa9a9b3))
                    .child(icon),
            )
            .child(div().flex_1().child(label))
            .when(!shortcut.is_empty(), |this| {
                this.child(
                    div()
                        .text_size(px(10.5))
                        .text_color(rgb(0x74747e))
                        .child(shortcut),
                )
            })
            .on_click(on_click)
    }

    fn hud(&self, window_width: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let duration = self.engine.as_ref().map(|e| e.info.duration).unwrap_or(0.0);
        let position = self.engine.as_ref().map(Engine::position).unwrap_or(0.0);
        let position_fraction = if duration > 0.0 {
            (position / duration) as f32
        } else {
            0.0
        };
        let seek = self.seek_preview.unwrap_or(position_fraction);
        let shown_position = self
            .seek_preview
            .map(|fraction| fraction as f64 * duration)
            .unwrap_or(position);
        let (_, hud_width) = hud_metrics(window_width);
        let volume = self.settings.volume.clamp(0.0, 1.0);

        div()
            .w(px(hud_width))
            .px(px(14.0))
            .py(px(9.0))
            .rounded_lg()
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(5.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .w(px(46.0))
                            .text_size(px(10.5))
                            .text_color(rgb(MUTED))
                            .child(fmt_time(shown_position)),
                    )
                    .child(
                        div()
                            .id("seek-track")
                            .flex_1()
                            .h(px(16.0))
                            .flex()
                            .items_center()
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, cx.listener(Self::seek_click))
                            .on_mouse_move(cx.listener(Self::seek_drag_move))
                            .on_mouse_up(MouseButton::Left, cx.listener(Self::seek_end))
                            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::seek_end))
                            .child(
                                div()
                                    .relative()
                                    .w_full()
                                    .h(px(4.0))
                                    .rounded_full()
                                    .bg(rgb(0x31313a))
                                    .child(
                                        div()
                                            .absolute()
                                            .left(px(0.0))
                                            .top(px(0.0))
                                            .h(px(4.0))
                                            .w(relative(seek.clamp(0.0, 1.0)))
                                            .rounded_full()
                                            .bg(rgb(ACCENT)),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .w(px(46.0))
                            .text_size(px(10.5))
                            .text_color(rgb(MUTED))
                            .child(fmt_time(duration)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .child(self.icon_button(
                        "prev",
                        ICON_PREV,
                        30.0,
                        cx.listener(|this, _: &ClickEvent, _, cx| this.prev_media(cx)),
                    ))
                    .child(self.play_button(cx))
                    .child(self.icon_button(
                        "next",
                        ICON_NEXT,
                        30.0,
                        cx.listener(|this, _: &ClickEvent, _, cx| this.next_media(cx)),
                    ))
                    .child(div().flex_1())
                    .child(self.icon_button(
                        "mute",
                        if self.settings.muted {
                            ICON_MUTE
                        } else {
                            ICON_VOLUME
                        },
                        30.0,
                        cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_mute(cx)),
                    ))
                    .child(
                        div()
                            .id("volume-track")
                            .w(px(64.0))
                            .h(px(16.0))
                            .flex()
                            .items_center()
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, cx.listener(Self::volume_click))
                            .on_mouse_move(cx.listener(Self::volume_drag_move))
                            .on_mouse_up(MouseButton::Left, cx.listener(Self::volume_end))
                            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::volume_end))
                            .child(
                                div()
                                    .relative()
                                    .w_full()
                                    .h(px(4.0))
                                    .rounded_full()
                                    .bg(rgb(0x31313a))
                                    .child(
                                        div()
                                            .absolute()
                                            .left(px(0.0))
                                            .top(px(0.0))
                                            .h(px(4.0))
                                            .w(relative(volume))
                                            .rounded_full()
                                            .bg(if self.settings.muted {
                                                rgb(0x6a6a74)
                                            } else {
                                                rgb(0xd6d6dc)
                                            }),
                                    ),
                            ),
                    )
                    .child(self.speed_chip(cx))
                    .child(self.icon_button(
                        "queue",
                        ICON_QUEUE,
                        30.0,
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.show_queue = !this.show_queue;
                            cx.notify();
                        }),
                    ))
                    .child(self.icon_button(
                        "settings",
                        ICON_SETTINGS,
                        30.0,
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.show_settings = true;
                            this.show_help = false;
                            cx.notify();
                        }),
                    ))
                    .child(self.icon_button(
                        "fullscreen",
                        ICON_FULLSCREEN,
                        30.0,
                        cx.listener(|_this, _: &ClickEvent, window, cx| {
                            window.toggle_fullscreen();
                            cx.notify();
                        }),
                    )),
            )
    }

    fn play_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("play")
            .size(px(38.0))
            .rounded_full()
            .bg(rgb(0xececf0))
            .text_color(rgb(0x111114))
            .flex()
            .items_center()
            .justify_center()
            .font_family(ICON_FONT)
            .text_size(px(15.0))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(0xffffff)))
            .child(if self.paused { ICON_PLAY } else { ICON_PAUSE })
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_play(cx)))
    }

    fn icon_button(
        &self,
        id: &'static str,
        icon: &'static str,
        size: f32,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .size(px(size))
            .rounded_md()
            .flex()
            .items_center()
            .justify_center()
            .font_family(ICON_FONT)
            .text_size(px(14.0))
            .text_color(rgb(0xd2d2d9))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(0x26262e)).text_color(rgb(0xffffff)))
            .child(icon)
            .on_click(on_click)
    }

    fn speed_chip(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("speed")
            .h(px(26.0))
            .min_w(px(46.0))
            .px(px(8.0))
            .rounded_full()
            .bg(rgb(0x24242b))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(10.5))
            .text_color(rgb(0xc6c6cf))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(0x2d2d37)).text_color(rgb(0xffffff)))
            .child(fmt_speed(self.settings.speed))
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.cycle_speed(cx)))
    }

    fn settings_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let card = div()
            .occlude()
            .w(px(560.0))
            .max_h(relative(0.86))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_lg()
            .shadow_lg()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(18.0))
                    .py(px(14.0))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(17.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("Settings"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(rgb(MUTED))
                                    .child("Playback, library and watch history"),
                            ),
                    )
                    .child(self.icon_button(
                        "close-settings",
                        ICON_CLOSE,
                        30.0,
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.show_settings = false;
                            cx.notify();
                        }),
                    )),
            )
            .child(
                div()
                    .id("settings-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .px(px(18.0))
                    .pb(px(16.0))
                    .child(section_label("Playback"))
                    .child(self.switch_row(
                        "set-hwdec",
                        "Hardware decoding",
                        self.settings.hwdec,
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.settings.hwdec = !this.settings.hwdec;
                            this.settings.save();
                            cx.notify();
                        }),
                    ))
                    .child(self.switch_row(
                        "set-loop",
                        "Loop current file",
                        self.settings.loop_file,
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.settings.loop_file = !this.settings.loop_file;
                            if let Some(engine) = &mut this.engine {
                                engine.loop_file = this.settings.loop_file;
                            }
                            this.settings.save();
                            cx.notify();
                        }),
                    ))
                    .child(self.switch_row(
                        "set-subs",
                        "Sidecar subtitles",
                        self.settings.subtitles,
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.settings.subtitles = !this.settings.subtitles;
                            this.settings.save();
                            cx.notify();
                        }),
                    ))
                    .child(self.switch_row(
                        "set-remember",
                        "Remember watch position and last session",
                        self.settings.remember_position,
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.settings.remember_position = !this.settings.remember_position;
                            if !this.settings.remember_position {
                                this.settings.resume_positions.clear();
                                this.settings.last_playlist.clear();
                                this.settings.last_playlist_index = 0;
                            }
                            this.settings.save();
                            cx.notify();
                        }),
                    ))
                    .child(section_label("Library"))
                    .child(self.action_row(
                        "set-open",
                        ICON_OPEN,
                        "Open file or playlist",
                        cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.show_settings = false;
                            this.open_file(window, cx);
                            cx.notify();
                        }),
                    ))
                    .child(self.action_row(
                        "set-magnet",
                        ICON_DOWNLOAD,
                        "Open magnet from clipboard",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.show_settings = false;
                            this.open_clipboard_magnet(cx);
                            cx.notify();
                        }),
                    ))
                    .child(self.action_row(
                        "set-clear",
                        ICON_DELETE,
                        "Clear watch history",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.settings.resume_positions.clear();
                            this.settings.resume_speeds.clear();
                            this.settings.save();
                            this.notice = Some("Watch history cleared".into());
                            cx.notify();
                        }),
                    ))
                    .child(section_label("About"))
                    .child(
                        div()
                            .pt(px(6.0))
                            .text_size(px(11.5))
                            .text_color(rgb(MUTED))
                            .child(format!(
                                "Nova Player {}  |  Native FFmpeg  |  {} mpv options stored\nTorrents stream through a local rqbit sidecar while they download.",
                                env!("CARGO_PKG_VERSION"),
                                crate::mpv_options::MPV_OPTIONS.len()
                            )),
                    ),
            );
        self.modal_backdrop("settings-backdrop", card, cx)
    }

    fn help_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let card = div()
            .occlude()
            .w(px(460.0))
            .max_h(relative(0.86))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_lg()
            .shadow_lg()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(18.0))
                    .py(px(14.0))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(
                        div()
                            .text_size(px(17.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("Keyboard shortcuts"),
                    )
                    .child(self.icon_button(
                        "close-help",
                        ICON_CLOSE,
                        30.0,
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.show_help = false;
                            cx.notify();
                        }),
                    )),
            )
            .child(
                div()
                    .id("help-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .px(px(18.0))
                    .py(px(8.0))
                    .child(help_row("Space / P / K", "Play or pause"))
                    .child(help_row("Left / Right", "Seek -5 s / +5 s"))
                    .child(help_row("Shift + Left / Right", "Seek -1 s / +1 s"))
                    .child(help_row("Up / Down", "Volume +5 % / -5 %"))
                    .child(help_row("M", "Mute"))
                    .child(help_row("F / F11", "Fullscreen"))
                    .child(help_row("N / B", "Next / previous queue item"))
                    .child(help_row("L", "Toggle queue"))
                    .child(help_row("O", "Open file or playlist"))
                    .child(help_row("T", "Open clipboard magnet"))
                    .child(help_row("Ctrl+S", "Settings"))
                    .child(help_row("Q", "Quit"))
                    .child(help_row("Esc", "Close menu or dialog")),
            );
        self.modal_backdrop("help-backdrop", card, cx)
    }

    fn modal_backdrop(
        &self,
        id: &'static str,
        card: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(id)
            .absolute()
            .inset_0()
            .bg(rgba(0x000000b4))
            .flex()
            .items_center()
            .justify_center()
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.show_settings = false;
                this.show_help = false;
                this.open_menu = None;
                cx.notify();
            }))
            .child(card)
    }

    fn switch_row(
        &self,
        id: &'static str,
        label: &'static str,
        value: bool,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .h(px(44.0))
            .px(px(4.0))
            .border_b_1()
            .border_color(rgb(0x232329))
            .flex()
            .items_center()
            .justify_between()
            .cursor_pointer()
            .hover(|s| s.bg(rgb(0x1d1d24)))
            .child(div().text_size(px(12.5)).child(label))
            .child(
                div()
                    .w(px(36.0))
                    .h(px(20.0))
                    .rounded_full()
                    .bg(if value { rgb(ACCENT) } else { rgb(0x3a3a44) })
                    .p(px(2.0))
                    .flex()
                    .items_center()
                    .when(value, |this| this.justify_end())
                    .child(div().size(px(16.0)).rounded_full().bg(rgb(0xf2f2f4))),
            )
            .on_click(on_click)
    }

    fn action_row(
        &self,
        id: &'static str,
        icon: &'static str,
        label: &'static str,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .h(px(44.0))
            .px(px(4.0))
            .border_b_1()
            .border_color(rgb(0x232329))
            .flex()
            .items_center()
            .justify_between()
            .cursor_pointer()
            .hover(|s| s.bg(rgb(0x1d1d24)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .w(px(18.0))
                            .font_family(ICON_FONT)
                            .text_size(px(13.0))
                            .text_color(rgb(0xa9a9b3))
                            .child(icon),
                    )
                    .child(div().text_size(px(12.5)).child(label)),
            )
            .child(
                div()
                    .font_family(ICON_FONT)
                    .text_size(px(11.0))
                    .text_color(rgb(MUTED))
                    .child(ICON_CHEVRON),
            )
            .on_click(on_click)
    }

    fn queue_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .absolute()
            .top(px(52.0))
            .right(px(16.0))
            .bottom(px(126.0))
            .w(px(320.0))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_lg()
            .shadow_lg()
            .flex()
            .flex_col()
            .occlude()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(14.0))
                    .py(px(10.0))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .font_family(ICON_FONT)
                                    .text_size(px(13.0))
                                    .text_color(rgb(0xa9a9b3))
                                    .child(ICON_QUEUE),
                            )
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("Queue"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(MUTED))
                                    .child(format!("{}", self.playlist.len())),
                            ),
                    )
                    .child(self.icon_button(
                        "close-queue",
                        ICON_CLOSE,
                        26.0,
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.show_queue = false;
                            cx.notify();
                        }),
                    )),
            )
            .child(
                div()
                    .id("queue-list")
                    .flex_1()
                    .overflow_y_scroll()
                    .px(px(6.0))
                    .py(px(6.0))
                    .children(self.playlist.iter().enumerate().map(|(index, path)| {
                        let current = index == self.playlist_index;
                        div()
                            .id(gpui::ElementId::named_usize("queue-row", index))
                            .h(px(38.0))
                            .px(px(8.0))
                            .rounded_md()
                            .flex()
                            .items_center()
                            .gap(px(9.0))
                            .bg(if current { rgb(0x232a3a) } else { rgb(SURFACE) })
                            .text_color(if current { rgb(TEXT) } else { rgb(0xc0c0c8) })
                            .text_size(px(12.0))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x22222a)))
                            .child(
                                div()
                                    .w(px(18.0))
                                    .text_size(px(9.5))
                                    .text_color(rgb(MUTED))
                                    .child(format!("{}", index + 1)),
                            )
                            .child(div().flex_1().overflow_hidden().child(entry_label(path)))
                            .child(div().w(px(3.0)).h(px(16.0)).rounded_full().bg(if current {
                                rgb(ACCENT)
                            } else {
                                rgb(SURFACE)
                            }))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.open_playlist_item(index);
                                cx.notify();
                            }))
                    })),
            )
    }

    fn empty_state(&self, top: f32) -> impl IntoElement {
        div()
            .absolute()
            .top(px(top))
            .left_0()
            .right_0()
            .bottom_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(12.0))
            .child(
                div()
                    .size(px(64.0))
                    .rounded_lg()
                    .bg(rgb(ACCENT))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(30.0))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(rgb(0x0d0d10))
                    .child("N"),
            )
            .child(
                div()
                    .text_size(px(23.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("Nova Player"),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(rgb(MUTED))
                    .child("Open a file, playlist, or magnet link to begin"),
            )
            .child(
                div()
                    .mt(px(10.0))
                    .flex()
                    .gap(px(18.0))
                    .text_size(px(10.5))
                    .text_color(rgb(0x6f6f78))
                    .child("O  Open")
                    .child("T  Torrent")
                    .child("Ctrl+S  Settings"),
            )
    }

    fn torrent_loading(&self) -> impl IntoElement {
        let status = self
            .torrent_status
            .clone()
            .unwrap_or_else(|| "Fetching torrent metadata...".into());
        div()
            .absolute()
            .inset_0()
            .bg(rgba(0x000000a0))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .px(px(18.0))
                    .py(px(14.0))
                    .rounded_lg()
                    .bg(rgb(SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .shadow_lg()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .font_family(ICON_FONT)
                            .text_size(px(16.0))
                            .text_color(rgb(ACCENT))
                            .child(ICON_DOWNLOAD),
                    )
                    .child(div().text_size(px(12.5)).child(status)),
            )
    }

    fn toast(&self, message: gpui::SharedString, is_error: bool) -> impl IntoElement {
        div()
            .absolute()
            .bottom(px(122.0))
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(
                div()
                    .max_w(px(620.0))
                    .px(px(12.0))
                    .py(px(7.0))
                    .rounded_md()
                    .bg(if is_error {
                        rgb(0x2a1316)
                    } else {
                        rgb(0x1c1c22)
                    })
                    .border_1()
                    .border_color(if is_error { rgb(0x5a2228) } else { rgb(BORDER) })
                    .text_size(px(11.5))
                    .text_color(if is_error {
                        rgb(0xff9aa2)
                    } else {
                        rgb(0xc8c8cf)
                    })
                    .child(message),
            )
    }

    fn set_speed_value(&mut self, speed: f32, cx: &mut Context<Self>) {
        let speed = speed.clamp(0.05, 16.0);
        self.settings.speed = speed;
        if let Some(engine) = &mut self.engine {
            engine.set_speed(speed);
        }
        self.remember_current();
        cx.notify();
    }

    fn nudge_speed(&mut self, factor: f32, cx: &mut Context<Self>) {
        self.set_speed_value(self.settings.speed * factor, cx);
    }
}

/// Native menu-bar rule: hovering only changes the open menu; it never opens
/// one from the closed state.
fn hover_switch(open: Option<MenuId>, hovered: MenuId) -> Option<MenuId> {
    match open {
        Some(current) if current != hovered => Some(hovered),
        other => other,
    }
}

fn session_entry_available(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text.starts_with("magnet:") || crate::probe::is_http_url(path) || path.is_file()
}

/// Prefer the saved queue index; if that file moved or was deleted, scan
/// forward then wrap to the start. Keep the saved index if nothing survives so
/// the caller still reports the real error.
fn restore_index(len: usize, saved: usize, available: impl Fn(usize) -> bool) -> usize {
    if len == 0 {
        return 0;
    }
    let saved = saved.min(len - 1);
    (saved..len)
        .chain(0..saved)
        .find(|&index| available(index))
        .unwrap_or(saved)
}

fn menu_separator() -> gpui::Div {
    div().h(px(1.0)).mx(px(10.0)).my(px(4.0)).bg(rgb(BORDER))
}

fn section_label(text: &'static str) -> gpui::Div {
    div()
        .mt(px(16.0))
        .mb(px(2.0))
        .text_size(px(10.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(0x74747e))
        .child(text.to_ascii_uppercase())
}

fn help_row(keys: &'static str, action: &'static str) -> gpui::Div {
    div()
        .h(px(34.0))
        .flex()
        .items_center()
        .justify_between()
        .border_b_1()
        .border_color(rgb(0x232329))
        .child(
            div()
                .text_size(px(11.5))
                .text_color(rgb(0xc8c8cf))
                .child(keys),
        )
        .child(
            div()
                .text_size(px(11.5))
                .text_color(rgb(MUTED))
                .child(action),
        )
}

fn entry_label(path: &Path) -> String {
    let text = path.to_string_lossy();
    if text.starts_with("magnet:") {
        return "Magnet stream".into();
    }
    if let Some((_, rest)) = text.split_once("://") {
        let path_start = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
        let clean = rest[path_start..].split(['?', '#']).next().unwrap_or("");
        let tail = clean.rsplit(['/', '\\']).next().unwrap_or("");
        return if tail.is_empty() {
            "Remote stream".into()
        } else {
            tail.to_owned()
        };
    }
    player::title_of(path)
}

fn fmt_speed(speed: f32) -> String {
    let rounded = (speed * 100.0).round() / 100.0;
    if (rounded - rounded.round()).abs() < f32::EPSILON {
        format!("{rounded:.0}x")
    } else {
        format!("{rounded:.2}x")
    }
}

fn hud_metrics(window_width: f32) -> (f32, f32) {
    let width = (window_width - 2.0 * HUD_MARGIN).clamp(360.0, HUD_MAX_W);
    ((window_width - width) / 2.0, width)
}

fn seek_metrics(window_width: f32) -> (f32, f32) {
    let (left, width) = hud_metrics(window_width);
    (
        left + 14.0 + 46.0 + 10.0,
        (width - 28.0 - 2.0 * 46.0 - 2.0 * 10.0).max(40.0),
    )
}

/// The HUD lays out the volume track 64 px wide, 222 px in from its right
/// edge (padding, three icon buttons, speed chip and gaps).
fn volume_metrics(window_width: f32) -> (f32, f32) {
    let (left, width) = hud_metrics(window_width);
    (left + width - 222.0, 64.0)
}

fn fmt_time(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "--:--".into();
    }
    let s = secs as u64;
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn frame_to_image(frame: &VideoFrame) -> Option<Arc<RenderImage>> {
    let mut rgba = frame.rgba.clone();
    for px in rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2); // RGBA -> BGRA, matching GPUI's RenderImage
    }
    let buffer = image::RgbaImage::from_raw(frame.width, frame.height, rgba)?;
    let frame = Frame::new(buffer);
    Some(Arc::new(RenderImage::new(SmallVec::from_elem(frame, 1))))
}

impl Render for GpuiPlayer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.focused_once {
            window.focus(&self.focus);
            self.focused_once = true;
        }
        self.poll_torrent(window);
        let window_title = if self.engine.is_none() {
            "Nova Player".to_string()
        } else {
            format!("{} - Nova Player", self.title)
        };
        if window_title != self.last_window_title {
            window.set_window_title(&window_title);
            self.last_window_title = window_title;
        }
        if self.engine.is_some() && self.last_session_save.elapsed() >= Duration::from_secs(10) {
            self.remember_current();
        }
        let finished = self
            .engine
            .as_ref()
            .map(|engine| !self.paused && engine.eof_reached())
            .unwrap_or(false);
        if finished && !self.settings.loop_file {
            self.advance_next(cx);
        }
        let mut live = false;
        if let Some(engine) = &self.engine {
            if let Some(frame) = engine.try_recv_frame() {
                self.video_size = Some((frame.width as f32, frame.height as f32));
                self.image = frame_to_image(&frame);
            }
            live = !self.paused;
        }
        if let Some(engine) = &self.engine {
            if live {
                window.request_animation_frame();
            }
            let _ = engine;
        }
        if self.hwnd.is_none() {
            self.hwnd = crate::win32::find_main_window();
            if let Some(hwnd) = self.hwnd {
                crate::win32::apply_window_chrome(hwnd, false);
                if let Ok(exe) = std::env::current_exe() {
                    let icon = exe.parent().map(|dir| dir.join("assets").join("nova.ico"));
                    if let Some(icon) = icon {
                        crate::win32::set_window_icon(hwnd, &icon);
                    }
                }
            }
        }
        if !self.placed {
            if let (Some(hwnd), Some([x, y, w, h])) = (self.hwnd, self.settings.window_geometry) {
                crate::win32::set_window_geometry(hwnd, x, y, w, h);
                self.last_geometry = Some([x, y, w, h]);
                self.placed = true;
            }
        }
        if let WindowBounds::Windowed(_) = window.window_bounds() {
            if let Some(hwnd) = self.hwnd {
                if !crate::win32::is_maximized(hwnd)
                    && self.last_geometry_save.elapsed().as_secs_f32() > 1.0
                {
                    if let Some(geometry) = crate::win32::window_geometry(hwnd) {
                        if self.last_geometry != Some(geometry) {
                            self.last_geometry = Some(geometry);
                            self.last_geometry_save = Instant::now();
                            self.settings.window_geometry = Some(geometry);
                            self.settings.save();
                        }
                    }
                }
            }
        }
        let _ = &self.video_size;
        let cue = if self.settings.subtitles {
            self.subtitles.as_ref().and_then(|subs| {
                self.engine
                    .as_ref()
                    .and_then(|engine| subs.active(engine.position()).map(|text| text.to_owned()))
            })
        } else {
            None
        };
        let window_width = f32::from(window.bounds().size.width);
        let fullscreen = matches!(window.window_bounds(), WindowBounds::Fullscreen(_));
        let menu_height = if fullscreen { 0.0 } else { 38.0 };
        let video_area = (
            window_width,
            (f32::from(window.bounds().size.height) - menu_height).max(1.0),
        );
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(0x0b0b0c))
            .text_color(rgb(TEXT))
            .font_family("Segoe UI")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::handle_key))
            .child(
                div()
                    .flex_1()
                    .relative()
                    .flex()
                    .flex_col()
                    .justify_end()
                    .pt(px(menu_height))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _, cx| {
                            if this.open_menu.is_some() {
                                this.open_menu = None;
                                cx.notify();
                            }
                            this.notice = None;
                        }),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(menu_height))
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .bg(rgb(0x000000))
                            .child(self.video_element(video_area)),
                    )
                    .when(
                        self.engine.is_none() && self.torrent_status.is_none(),
                        |this| this.child(self.empty_state(menu_height)),
                    )
                    .when(self.engine.is_some(), |this| {
                        this.child(
                            div()
                                .w_full()
                                .flex()
                                .justify_center()
                                .px(px(HUD_MARGIN))
                                .pb(px(18.0))
                                .child(self.hud(window_width, cx)),
                        )
                    })
                    .when_some(cue, |this, text| {
                        this.child(
                            div()
                                .absolute()
                                .bottom(px(128.0))
                                .left_0()
                                .right_0()
                                .flex()
                                .justify_center()
                                .child(
                                    div()
                                        .px(px(10.0))
                                        .py(px(4.0))
                                        .rounded_md()
                                        .bg(rgba(0x000000d8))
                                        .text_color(rgb(0xffffff))
                                        .text_size(px(19.0))
                                        .child(text),
                                ),
                        )
                    })
                    .when(self.torrent_status.is_some(), |this| {
                        this.child(self.torrent_loading())
                    })
                    .when(self.show_queue, |this| this.child(self.queue_panel(cx)))
                    .when(self.show_settings, |this| {
                        this.child(self.settings_modal(cx))
                    })
                    .when(self.show_help, |this| this.child(self.help_modal(cx)))
                    .when_some(self.error.clone(), |this, error| {
                        this.child(self.toast(error, true))
                    })
                    .when_some(self.notice.clone(), |this, notice| {
                        this.child(self.toast(notice, false))
                    }),
            )
            .when(!fullscreen, |this| this.child(self.menu_bar(cx)))
    }
}

pub fn run() {
    crate::runtime::prepend_bundled_tools_to_path();
    crate::diag::init();
    let mut settings = Settings::load();
    Application::new().run(move |cx: &mut App| {
        let geometry = settings
            .window_geometry
            .filter(|[_, _, w, h]| *w >= 640 && *h >= 400)
            .or_else(|| crate::win32::initial_window_geometry(1280, 760));
        if settings.window_geometry.is_none() {
            settings.window_geometry = geometry;
        }
        let settings_for_view = settings.clone();
        let bounds = geometry
            .map(|[x, y, w, h]| {
                WindowBounds::Windowed(Bounds {
                    origin: point(px(x as f32), px(y as f32)),
                    size: size(px(w as f32), px(h as f32)),
                })
            })
            .unwrap_or_else(|| WindowBounds::centered(size(px(1280.0), px(760.0)), cx));
        let options = WindowOptions {
            window_bounds: Some(bounds),
            titlebar: Some(TitlebarOptions {
                title: Some("Nova Player".into()),
                appears_transparent: false,
                ..Default::default()
            }),
            window_background: WindowBackgroundAppearance::Opaque,
            window_min_size: Some(size(px(640.0), px(400.0))),
            ..Default::default()
        };
        cx.open_window(options, move |window, cx| {
            let view = cx.new(|cx| GpuiPlayer::new(cx, settings_for_view.clone()));
            let focus = view.read(cx).focus.clone();
            window.focus(&focus);
            view
        })
        .unwrap();
        cx.activate(true);
    });
}

#[cfg(test)]
mod label_tests {
    use super::entry_label;
    use std::path::Path;

    #[test]
    fn url_labels_use_only_the_last_path_segment() {
        for url in [
            "https://alice:password@example.test",
            "https://alice:password@example.test/",
            "https://alice:password@example.test?token=secret",
            "ftp://alice:password@example.test",
        ] {
            let label = entry_label(Path::new(url));
            assert_eq!(label, "Remote stream", "{url}");
            assert!(!label.contains("alice") && !label.contains("password"));
        }
        assert_eq!(
            entry_label(Path::new(
                "https://alice:password@example.test/media/clip.mp4?token=secret"
            )),
            "clip.mp4"
        );
    }
}

#[cfg(test)]
mod menu_tests {
    use super::{hover_switch, restore_index, MenuId};

    #[test]
    fn restore_prefers_saved_then_scans_forward_and_wraps() {
        assert_eq!(restore_index(3, 1, |_| true), 1);
        assert_eq!(restore_index(3, 1, |index| index == 2), 2);
        assert_eq!(restore_index(3, 2, |index| index == 0), 0);
        assert_eq!(restore_index(3, 1, |_| false), 1);
        assert_eq!(restore_index(0, 9, |_| true), 0);
        // Out-of-range saved indexes clamp to the last item.
        assert_eq!(restore_index(3, 99, |_| true), 2);
    }

    #[test]
    fn hovering_switches_only_while_a_menu_is_open() {
        assert_eq!(hover_switch(None, MenuId::Media), None);
        assert_eq!(
            hover_switch(Some(MenuId::Media), MenuId::Playback),
            Some(MenuId::Playback)
        );
        assert_eq!(
            hover_switch(Some(MenuId::Media), MenuId::Media),
            Some(MenuId::Media)
        );
        assert_eq!(
            hover_switch(Some(MenuId::View), MenuId::Help),
            Some(MenuId::Help)
        );
    }
}

//! Native Wayland/KDE/Hyprland GPUI front end.
//!
//! The Windows host owns Win32 chrome, SMTC and the tray. This host shares the
//! player core and the host-driven views, using GPUI's Wayland backend
//! (fractional scale, viewporter, xdg-decoration and activation) and MPRIS for
//! desktop media controls.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    div, img, point, px, relative, rgb, rgba, size, AnyElement, App, Application, Bounds,
    ClickEvent, Context, Entity, FocusHandle, Focusable, ImageSource, KeyDownEvent, MouseButton,
    MouseDownEvent, ObjectFit, Render, RenderImage, SharedString, TitlebarOptions, Window,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions,
};
use image::Frame;
use smallvec::SmallVec;

use crate::engine::VideoFrame;
use crate::magnet_ui::{MagnetConfig, MagnetId, MagnetSession, TorrentMetadata};
use crate::media_keys::MediaCommand;
use crate::mini_player::TransportState;
use crate::playback::Playback;
use crate::playback_session::QueueItem;
use crate::probe;
use crate::settings::Settings;
use crate::torrent::{self, TorrentResolved, TorrentServer};
use crate::ui_magnet::{MagnetEvent, MagnetPhase, MagnetView};
use crate::ui_mini::{MiniEvent, MiniView};
use crate::ui_open_dialog::{OpenDialogEvent, OpenDialogView, ValidationRequest};
use crate::ui_pip::PipVideo;
use crate::ui_playlist::{PlaylistEvent, PlaylistView};
use crate::window_state::{DisplayState, Rect, WindowState};

const SURFACE: u32 = 0x151518;
const PANEL: u32 = 0x1a1a20;
const BORDER: u32 = 0x2a2a32;
const TEXT: u32 = 0xe8e8ec;
const MUTED: u32 = 0x8b8b95;
const ACCENT: u32 = 0x7aa2ff;
const DANGER: u32 = 0xff9aa2;
const FONT: &str = "Noto Sans";

struct ResumePrompt {
    position: f64,
    session: bool,
}

struct MagnetOpenResult {
    generation: u64,
    result: Result<TorrentResolved, String>,
}

pub struct LinuxPlayer {
    playback: Option<Playback>,
    playing_source: Option<PathBuf>,
    image: Option<Arc<RenderImage>>,
    video_size: Option<(f32, f32)>,
    title: SharedString,
    paused: bool,
    error: Option<SharedString>,
    notice: Option<SharedString>,
    settings: Settings,
    window_state: WindowState,
    focus: FocusHandle,
    focused_once: bool,
    playlist: Vec<PathBuf>,
    playlist_index: usize,
    resume_prompt: Option<ResumePrompt>,
    last_session_save: Instant,
    last_title: String,
    open_dialog_view: Entity<OpenDialogView>,
    show_open_dialog: bool,
    magnet_view: Entity<MagnetView>,
    magnet_session: MagnetSession,
    magnet_fetch: Option<MagnetId>,
    magnet_torrent: Option<TorrentResolved>,
    show_magnet: bool,
    torrent_server: Option<TorrentServer>,
    torrent_rx: Option<Receiver<MagnetOpenResult>>,
    torrent_status: Option<SharedString>,
    open_generation: u64,
    playlist_view: Entity<PlaylistView>,
    show_queue: bool,
    pip_view: Entity<MiniView>,
    pip_video: Entity<PipVideo>,
    pip_window: Option<WindowHandle<MiniView>>,
    pip_open: bool,
    subtitles: Option<crate::subs::Subtitles>,
    smtc: Option<crate::smtc::Smtc>,
    last_smtc_sync: Instant,
}

impl Focusable for LinuxPlayer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl LinuxPlayer {
    pub fn new(cx: &mut Context<Self>, settings: Settings, window_state: WindowState) -> Self {
        let open_dialog_view = cx.new(|_| OpenDialogView::new());
        let magnet_view = cx.new(MagnetView::new);
        let playlist_view = cx.new(|_| PlaylistView::new());
        let pip_view = cx.new(MiniView::new);
        let pip_video = cx.new(PipVideo::new);
        let smtc = match crate::smtc::Smtc::new() {
            Ok(smtc) => Some(smtc),
            Err(error) => {
                crate::diag::warn(format_args!("MPRIS unavailable: {error}"));
                None
            }
        };
        let resume_prompt = if settings.remember_position && !settings.last_playlist.is_empty() {
            let key = settings
                .last_playlist
                .get(
                    settings
                        .last_playlist_index
                        .min(settings.last_playlist.len().saturating_sub(1)),
                )
                .map(|source| probe::source_key(Path::new(source)))
                .unwrap_or_default();
            Some(ResumePrompt {
                position: settings.resume_positions.get(&key).copied().unwrap_or(0.0),
                session: true,
            })
        } else {
            None
        };
        let mut this = Self {
            playback: None,
            playing_source: None,
            image: None,
            video_size: None,
            title: "Nova Player".into(),
            paused: false,
            error: None,
            notice: None,
            settings,
            window_state,
            focus: cx.focus_handle(),
            focused_once: false,
            playlist: Vec::new(),
            playlist_index: 0,
            resume_prompt,
            last_session_save: Instant::now(),
            last_title: String::new(),
            open_dialog_view,
            show_open_dialog: false,
            magnet_view,
            magnet_session: MagnetSession::new(MagnetConfig::default()),
            magnet_fetch: None,
            magnet_torrent: None,
            show_magnet: false,
            torrent_server: None,
            torrent_rx: None,
            torrent_status: None,
            open_generation: 0,
            playlist_view,
            show_queue: false,
            pip_view,
            pip_video,
            pip_window: None,
            pip_open: false,
            subtitles: None,
            smtc,
            last_smtc_sync: Instant::now(),
        };
        if let Ok(requests) = crate::desktop_core::parse_argv(std::env::args().skip(1)) {
            let paths: Vec<PathBuf> = requests
                .iter()
                .flat_map(crate::desktop_core::expand)
                .collect();
            if !paths.is_empty() {
                this.resume_prompt = None;
                this.start_queue(paths);
            }
        }
        this
    }

    fn close_playback(&mut self) {
        self.playback = None;
        self.playing_source = None;
        self.image = None;
        self.video_size = None;
        self.subtitles = None;
    }

    fn remember_current(&mut self) {
        if let Some(playback) = &self.playback {
            if let Some(path) = self.playlist.get(self.playlist_index) {
                let key = probe::source_key(path);
                let local = !probe::classify_source(path).is_remote();
                let position = playback.position();
                let duration = playback.duration();
                if self.settings.remember_position
                    && local
                    && position > 5.0
                    && (duration <= 0.0 || position < duration - 5.0)
                {
                    self.settings.resume_positions.insert(key.clone(), position);
                } else if local && duration > 0.0 && position >= duration - 5.0 {
                    self.settings.resume_positions.remove(&key);
                }
                self.settings.resume_speeds.insert(key, playback.speed());
            }
        }
        if self.settings.remember_position {
            self.settings.last_playlist = self
                .playlist
                .iter()
                .filter_map(|path| probe::session_source(path))
                .collect();
            self.settings.last_playlist_index = self
                .playlist_index
                .min(self.playlist.len().saturating_sub(1));
        }
        self.settings.save();
        self.last_session_save = Instant::now();
    }

    fn open_media_titled(&mut self, path: &Path, title: String) {
        let saved = if self.settings.remember_position && !probe::classify_source(path).is_remote()
        {
            let key = probe::source_key(path);
            self.settings
                .resume_positions
                .get(&key)
                .copied()
                .filter(|position| *position > 5.0)
        } else {
            None
        };
        match saved {
            Some(position) => {
                self.open_media_at(path, title, None, true);
                if let Some(prompt) = &mut self.resume_prompt {
                    prompt.position = position;
                }
            }
            None => self.open_media_at(path, title, None, false),
        }
    }

    fn open_media_at(&mut self, path: &Path, title: String, start: Option<f64>, ask: bool) {
        self.close_playback();
        self.resume_prompt = None;
        self.error = None;
        self.notice = None;
        match Playback::open(path, &self.settings, None, start) {
            Ok(mut playback) => {
                if ask {
                    playback.set_paused(true);
                }
                self.paused = ask;
                self.playing_source = Some(path.to_path_buf());
                self.subtitles = if !probe::classify_source(path).is_remote() {
                    crate::subs::load_for(path)
                } else {
                    None
                };
                self.playback = Some(playback);
                self.title = title.into();
                if ask {
                    self.resume_prompt = Some(ResumePrompt {
                        position: start.unwrap_or(0.0),
                        session: false,
                    });
                }
            }
            Err(error) => {
                crate::diag::error(format_args!("open failed: {error}"));
                self.title = title.into();
                self.error = Some(error.into());
            }
        }
    }

    fn open_playlist_item(&mut self, index: usize) {
        self.remember_current();
        self.open_playlist_index(index, None);
    }

    fn open_playlist_index(&mut self, index: usize, start: Option<f64>) {
        let Some(path) = self.playlist.get(index).cloned() else {
            return;
        };
        self.playlist_index = index;
        let text = path.to_string_lossy().into_owned();
        if text.starts_with("magnet:") {
            self.open_magnet(text);
        } else if let Some(start) = start {
            self.open_media_at(&path, entry_label(&path), Some(start), false);
        } else {
            self.open_media_titled(&path, entry_label(&path));
        }
    }

    fn start_queue(&mut self, paths: Vec<PathBuf>) {
        self.remember_current();
        self.cancel_pending_opens();
        if paths.is_empty() {
            self.playlist.clear();
            self.playlist_index = 0;
            self.close_playback();
            return;
        }
        self.playlist = paths;
        self.playlist_index = 0;
        self.open_playlist_index(0, None);
    }

    fn cancel_pending_opens(&mut self) {
        self.open_generation = self.open_generation.wrapping_add(1);
        self.torrent_rx = None;
        self.torrent_status = None;
        self.magnet_fetch = None;
        self.magnet_torrent = None;
        self.magnet_session.cancel();
        self.show_magnet = false;
    }

    fn resume_from_saved(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.resume_prompt.take() else {
            return;
        };
        if prompt.session {
            self.playlist = self
                .settings
                .last_playlist
                .iter()
                .map(PathBuf::from)
                .collect();
            let index = self
                .settings
                .last_playlist_index
                .min(self.playlist.len().saturating_sub(1));
            self.playlist_index = index;
            let start = (prompt.position > 5.0).then_some(prompt.position);
            self.open_playlist_index(index, start);
        } else {
            if let Some(playback) = &mut self.playback {
                playback.set_paused(false);
            }
            self.paused = false;
        }
        cx.notify();
    }

    fn start_over(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.resume_prompt.take() else {
            return;
        };
        if prompt.session {
            self.settings.last_playlist.clear();
            self.settings.last_playlist_index = 0;
            self.playlist.clear();
            self.playlist_index = 0;
            self.settings.save();
            cx.notify();
            return;
        }
        if let Some(path) = self.playing_source.clone() {
            let key = probe::source_key(&path);
            self.settings.resume_positions.remove(&key);
            self.settings.save();
        }
        if let Some(playback) = &mut self.playback {
            playback.seek(0.0);
            playback.set_paused(false);
        }
        self.paused = false;
        cx.notify();
    }

    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.resume_prompt.is_some() {
            return;
        }
        self.paused = !self.paused;
        if let Some(playback) = &mut self.playback {
            playback.set_paused(self.paused);
        }
        cx.notify();
    }

    fn set_volume(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.settings.volume = (self.settings.volume + delta).clamp(0.0, 1.0);
        if self.settings.volume > 0.0 {
            self.settings.muted = false;
        }
        if let Some(playback) = &mut self.playback {
            playback.set_volume(self.settings.volume);
            playback.set_muted(self.settings.muted);
        }
        self.settings.save();
        cx.notify();
    }

    fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        self.settings.muted = !self.settings.muted;
        if let Some(playback) = &mut self.playback {
            playback.set_muted(self.settings.muted);
        }
        self.settings.save();
        cx.notify();
    }

    fn seek_by(&mut self, delta: f64, cx: &mut Context<Self>) {
        let Some(playback) = &mut self.playback else {
            return;
        };
        let target = (playback.position() + delta).clamp(0.0, playback.duration().max(0.0));
        playback.seek(target);
        cx.notify();
    }

    fn seek_fraction(&mut self, fraction: f64, cx: &mut Context<Self>) {
        let Some(playback) = &mut self.playback else {
            return;
        };
        let duration = playback.duration();
        if duration > 0.0 {
            playback.seek(fraction.clamp(0.0, 1.0) * duration);
            cx.notify();
        }
    }

    fn next_media(&mut self, cx: &mut Context<Self>) {
        if self.playlist.len() > 1 {
            let next = (self.playlist_index + 1) % self.playlist.len();
            self.open_playlist_item(next);
        } else {
            self.seek_by(5.0, cx);
        }
        cx.notify();
    }

    fn prev_media(&mut self, cx: &mut Context<Self>) {
        if self.playlist.len() > 1 {
            let prev = (self.playlist_index + self.playlist.len() - 1) % self.playlist.len();
            self.open_playlist_item(prev);
        } else {
            self.seek_by(-5.0, cx);
        }
        cx.notify();
    }

    fn advance_next(&mut self) {
        if self.playlist_index + 1 < self.playlist.len() {
            self.open_playlist_item(self.playlist_index + 1);
        } else {
            self.paused = true;
            if let Some(playback) = &mut self.playback {
                playback.set_paused(true);
            }
            self.remember_current();
        }
    }

    fn open_file(&mut self, cx: &mut Context<Self>) {
        let Some(path) = crate::file_dialogs::open_file(
            "Open media",
            &[("Media and playlists", crate::player::MEDIA_EXTS)],
        ) else {
            return;
        };
        self.start_queue(vec![path]);
        cx.notify();
    }

    fn open_source_dialog(&mut self, cx: &mut Context<Self>) {
        self.show_open_dialog = true;
        self.show_queue = false;
        self.show_magnet = false;
        cx.notify();
    }

    fn drain_open_dialog_events(&mut self, cx: &mut Context<Self>) {
        let events = self.open_dialog_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                OpenDialogEvent::Open { source, .. } => {
                    self.show_open_dialog = false;
                    let value = source.value().to_owned();
                    if value.starts_with("magnet:?") {
                        self.open_magnet(value);
                    } else {
                        self.start_queue(vec![PathBuf::from(value)]);
                    }
                }
                OpenDialogEvent::Validate(ValidationRequest::Quality(request)) => {
                    self.show_open_dialog = false;
                    let value = request.source().as_str().to_owned();
                    self.start_queue(vec![PathBuf::from(value)]);
                }
                OpenDialogEvent::Validate(ValidationRequest::Source(_)) => {
                    self.show_open_dialog = false;
                    self.notice = Some("Network source validation is not connected.".into());
                }
                OpenDialogEvent::Cancel => self.show_open_dialog = false,
                _ => {}
            }
        }
    }

    fn open_magnet(&mut self, magnet: String) {
        let magnet = crate::url_prompt::normalize_magnet(&magnet);
        if let Err(error) = crate::url_prompt::PromptSource::parse(&magnet) {
            self.error = Some(error.into());
            return;
        }
        self.cancel_pending_opens();
        self.remember_current();
        self.playlist = vec![PathBuf::from(&magnet)];
        self.playlist_index = 0;
        self.close_playback();
        self.error = None;
        self.magnet_session = MagnetSession::new(MagnetConfig::default());
        if let Err(error) = self.magnet_session.paste(&magnet) {
            self.error = Some(error.into());
            return;
        }
        self.show_magnet = true;
        self.start_magnet_fetch();
    }

    fn start_magnet_fetch(&mut self) {
        self.magnet_torrent = None;
        let fetch = match self.magnet_session.begin_fetch() {
            Ok(fetch) => fetch,
            Err(error) => {
                self.error = Some(error.into());
                return;
            }
        };
        self.magnet_fetch = Some(fetch.id());
        let magnet = fetch.magnet().to_owned();
        self.torrent_status = Some("Fetching torrent metadata...".into());
        if self.torrent_server.is_none() {
            match TorrentServer::start() {
                Ok(server) => self.torrent_server = Some(server),
                Err(error) => {
                    self.torrent_status = None;
                    if let Some(id) = self.magnet_fetch.take() {
                        self.magnet_session.fetch_failed(id, &error);
                    }
                    self.error = Some(error.into());
                    return;
                }
            }
        }
        let Some(server) = &self.torrent_server else {
            return;
        };
        let port = server.port();
        let generation = self.open_generation;
        let (tx, rx) = std::sync::mpsc::channel();
        self.torrent_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(MagnetOpenResult {
                generation,
                result: torrent::resolve_magnet(port, &magnet),
            });
        });
    }

    fn poll_torrent(&mut self, window: &mut Window) {
        let received = self.torrent_rx.as_ref().map(|rx| rx.try_recv());
        match received {
            Some(Ok(result)) => {
                self.torrent_rx = None;
                if result.generation != self.open_generation {
                    return;
                }
                let Some(id) = self.magnet_fetch.take() else {
                    return;
                };
                match result.result {
                    Ok(resolved) => {
                        self.torrent_status = None;
                        let metadata = TorrentMetadata {
                            title: Some(resolved.title.clone()),
                            files: resolved.files.clone(),
                        };
                        if self.magnet_session.fetch_succeeded(id, metadata) {
                            self.magnet_torrent = Some(resolved);
                        }
                    }
                    Err(error) => {
                        self.torrent_status = None;
                        self.magnet_session.fetch_failed(id, &error);
                    }
                }
            }
            Some(Err(TryRecvError::Empty)) => window.request_animation_frame(),
            Some(Err(TryRecvError::Disconnected)) => {
                self.torrent_rx = None;
                self.torrent_status = None;
                if let Some(id) = self.magnet_fetch.take() {
                    self.magnet_session
                        .fetch_failed(id, "torrent worker stopped");
                }
            }
            None => {}
        }
    }

    fn sync_magnet_view(&mut self, cx: &mut Context<Self>) {
        let phase = match self.magnet_session.state() {
            crate::magnet_ui::MagnetState::Parsing { .. }
            | crate::magnet_ui::MagnetState::FetchingMetadata { .. } => {
                MagnetPhase::FetchingMetadata
            }
            crate::magnet_ui::MagnetState::SelectingFiles { .. } => MagnetPhase::SelectingFiles,
            crate::magnet_ui::MagnetState::Buffering { .. } => MagnetPhase::Buffering,
            crate::magnet_ui::MagnetState::Playing { .. } => MagnetPhase::Playing,
            crate::magnet_ui::MagnetState::Error { .. } => MagnetPhase::Error,
            crate::magnet_ui::MagnetState::Cancelled { .. } => MagnetPhase::Cancelled,
        };
        let display_name = self.magnet_session.display_name().to_owned();
        let files = self.magnet_session.files().to_vec();
        let selected = self.magnet_session.selected().to_vec();
        let progress = self.magnet_session.progress().copied().unwrap_or_default();
        let issue = self.magnet_session.issue().cloned();
        self.magnet_view.update(cx, |view, cx| {
            let state = view.state_mut();
            state.set_phase(phase);
            state.set_display_name(&display_name);
            state.set_files(files, selected);
            state.set_progress(progress);
            state.set_issue(issue);
            cx.notify();
        });
    }

    fn drain_magnet_events(&mut self, cx: &mut Context<Self>) {
        let events = self.magnet_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                MagnetEvent::ToggleFile(index) => {
                    self.magnet_session.toggle_file(index);
                }
                MagnetEvent::Confirm(_) => {
                    match self.magnet_session.confirm_selection(Instant::now()) {
                        Ok(play) => self.start_magnet_play(play),
                        Err(error) => self.error = Some(error.into()),
                    }
                }
                MagnetEvent::Cancel | MagnetEvent::Close => {
                    self.magnet_session.cancel();
                    self.show_magnet = false;
                    self.torrent_status = None;
                }
                MagnetEvent::Retry => {
                    if self.magnet_session.retry().is_ok() {
                        self.start_magnet_fetch();
                    }
                }
                MagnetEvent::CopyDiagnostics => {
                    let text = self.magnet_view.read(cx).state().diagnostics_text();
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                    self.notice = Some("Magnet diagnostics copied".into());
                }
            }
        }
        if self.show_magnet {
            self.sync_magnet_view(cx);
        }
    }

    fn start_magnet_play(&mut self, request: crate::magnet_ui::PlayRequest) {
        let Some(resolved) = self.magnet_torrent.take() else {
            self.error = Some("torrent metadata is no longer available".into());
            return;
        };
        let Some(server) = self.torrent_server.as_ref() else {
            self.error = Some("torrent client stopped before playback".into());
            return;
        };
        let port = server.port();
        let urls: Vec<PathBuf> = request
            .file_indices
            .iter()
            .filter(|index| resolved.files.iter().any(|file| file.index == **index))
            .map(|index| PathBuf::from(torrent::stream_url(port, resolved.id, *index)))
            .collect();
        if urls.is_empty() {
            self.error = Some("select at least one playable file".into());
            return;
        }
        self.playlist = urls;
        self.playlist_index = 0;
        self.show_magnet = false;
        self.magnet_fetch = None;
        self.torrent_status = None;
        let first = self.playlist[0].clone();
        self.open_media_at(&first, request.title, None, false);
    }

    fn feed_queue(&mut self, cx: &mut Context<Self>) {
        let items: Vec<QueueItem> = self
            .playlist
            .iter()
            .map(|path| QueueItem::from_location(path.to_string_lossy()))
            .collect();
        let index = self.playlist_index;
        self.playlist_view
            .update(cx, |view, _| view.set_queue(items, index));
    }

    fn toggle_queue(&mut self, cx: &mut Context<Self>) {
        self.show_queue = !self.show_queue;
        if self.show_queue {
            self.feed_queue(cx);
            self.show_open_dialog = false;
            self.show_magnet = false;
        }
        cx.notify();
    }

    fn drain_playlist_events(&mut self, cx: &mut Context<Self>) {
        let events = self.playlist_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                PlaylistEvent::Play(index) => {
                    self.open_playlist_item(index);
                    self.show_queue = false;
                }
                PlaylistEvent::Remove(indices) => {
                    for index in indices.into_iter().rev() {
                        if index < self.playlist.len() {
                            self.playlist.remove(index);
                            if index < self.playlist_index {
                                self.playlist_index = self.playlist_index.saturating_sub(1);
                            }
                        }
                    }
                    if self.playlist.is_empty() {
                        self.close_playback();
                        self.show_queue = false;
                    }
                    self.feed_queue(cx);
                }
                PlaylistEvent::Close => self.show_queue = false,
                _ => {}
            }
        }
    }

    fn current_transport(&self) -> TransportState {
        let position = self
            .playback
            .as_ref()
            .map(Playback::position)
            .unwrap_or(0.0);
        let duration = self
            .playback
            .as_ref()
            .map(Playback::duration)
            .unwrap_or(0.0);
        TransportState {
            title: self.title.to_string(),
            position_secs: position,
            duration_secs: duration,
            playing: self.playback.is_some() && !self.paused,
            volume: self.settings.volume,
            muted: self.settings.muted,
            current_track: self.playing_source.clone(),
        }
    }

    fn toggle_pip(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pip_open {
            self.close_pip(cx);
            return;
        }
        let main = window.bounds();
        let origin = point(
            main.origin.x + main.size.width - px(376.0),
            main.origin.y + px(56.0),
        );
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                origin,
                size(px(360.0), px(260.0)),
            ))),
            titlebar: None,
            focus: true,
            show: true,
            kind: WindowKind::PopUp,
            is_movable: true,
            is_resizable: true,
            is_minimizable: false,
            app_id: Some("nova-player-pip".into()),
            window_min_size: Some(size(px(260.0), px(190.0))),
            window_background: WindowBackgroundAppearance::Opaque,
            ..Default::default()
        };
        let view = self.pip_view.clone();
        let opened = cx.open_window(options, move |window, cx| {
            window.set_window_title("Nova Player PiP");
            let focus = view.read(cx).focus();
            window.focus(&focus);
            view
        });
        match opened {
            Ok(handle) => {
                self.pip_window = Some(handle);
                self.pip_open = true;
                let video = self.pip_video.clone().into();
                let transport = self.current_transport();
                self.pip_view.update(cx, |view, cx| {
                    view.set_video_view(Some(video), cx);
                    view.set_transport(transport, cx);
                    view.set_always_on_top(true, cx);
                });
                self.sync_pip_video(cx);
                self.notice = Some("Picture in picture opened (Alt+P to close)".into());
            }
            Err(error) => {
                crate::diag::warn(format_args!("picture in picture unavailable: {error}"));
                self.notice = Some("Picture in picture could not open".into());
            }
        }
        cx.notify();
    }

    fn close_pip(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.pip_window.take() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        self.pip_open = false;
        self.pip_view
            .update(cx, |view, cx| view.set_video_view(None, cx));
        cx.notify();
    }

    fn sync_pip_video(&mut self, cx: &mut Context<Self>) {
        if !self.pip_open {
            return;
        }
        let image = self.image.clone();
        self.pip_video
            .update(cx, |view, cx| view.set_frame(image, cx));
    }

    fn drain_pip_events(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.pip_open {
            return;
        }
        let events = self.pip_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                MiniEvent::Close | MiniEvent::Hide => self.close_pip(cx),
                MiniEvent::Expand => {
                    self.close_pip(cx);
                    cx.activate(true);
                }
                MiniEvent::PlayPause => self.toggle_play(cx),
                MiniEvent::Next => self.next_media(cx),
                MiniEvent::Prev => self.prev_media(cx),
                MiniEvent::Seek(fraction) => self.seek_fraction(fraction, cx),
                MiniEvent::Volume(value) => {
                    self.settings.volume = (value as f32).clamp(0.0, 1.0);
                    if let Some(playback) = &mut self.playback {
                        playback.set_volume(self.settings.volume);
                    }
                }
                MiniEvent::Mute => self.toggle_mute(cx),
                MiniEvent::DragWindow => window.start_window_move(),
            }
        }
    }

    fn drain_smtc(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let commands: Vec<MediaCommand> = self
            .smtc
            .as_ref()
            .map(|smtc| std::iter::from_fn(|| smtc.try_recv_command().ok()).collect())
            .unwrap_or_default();
        for command in commands {
            match command {
                MediaCommand::PlayPause => self.toggle_play(cx),
                MediaCommand::Stop => {
                    self.paused = true;
                    if let Some(playback) = &mut self.playback {
                        playback.set_paused(true);
                        playback.seek(0.0);
                    }
                    self.remember_current();
                }
                MediaCommand::Next => self.next_media(cx),
                MediaCommand::Previous => self.prev_media(cx),
                MediaCommand::SeekForward => self.seek_by(10.0, cx),
                MediaCommand::SeekBack => self.seek_by(-10.0, cx),
                MediaCommand::VolumeUp => self.set_volume(0.05, cx),
                MediaCommand::VolumeDown => self.set_volume(-0.05, cx),
                MediaCommand::Mute => self.toggle_mute(cx),
                MediaCommand::Fullscreen => window.toggle_fullscreen(),
            }
        }
    }

    fn sync_smtc(&mut self) {
        if self.last_smtc_sync.elapsed() < Duration::from_millis(500) {
            return;
        }
        self.last_smtc_sync = Instant::now();
        let transport = self.current_transport();
        if let Some(smtc) = &self.smtc {
            smtc.update_transport(&transport, "", "");
        }
    }

    fn save_window(&mut self, window: &Window) {
        let bounds = window.bounds();
        let scale = window.scale_factor();
        let rect = Rect::new(
            (f32::from(bounds.origin.x) * scale).round() as i32,
            (f32::from(bounds.origin.y) * scale).round() as i32,
            (f32::from(bounds.size.width) * scale).round() as i32,
            (f32::from(bounds.size.height) * scale).round() as i32,
        );
        self.window_state.main.normal_bounds = Some(rect);
        self.window_state.main.dpi_scale = scale;
        self.window_state.main.display_state = match window.window_bounds() {
            WindowBounds::Fullscreen(_) => DisplayState::Fullscreen,
            WindowBounds::Maximized(_) => DisplayState::Maximized,
            WindowBounds::Windowed(_) => DisplayState::Normal,
        };
        self.window_state.save();
    }

    fn quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.remember_current();
        self.save_window(window);
        cx.quit();
    }

    fn handle_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        if self.resume_prompt.is_some() {
            if key.eq_ignore_ascii_case("enter") || key.eq_ignore_ascii_case("r") {
                self.resume_from_saved(cx);
            } else if key.eq_ignore_ascii_case("escape") || key.eq_ignore_ascii_case("s") {
                self.start_over(cx);
            }
            return;
        }
        if self.show_open_dialog {
            let _ = self
                .open_dialog_view
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_open_dialog_events(cx);
            return;
        }
        if self.show_magnet {
            let _ = self
                .magnet_view
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_magnet_events(cx);
            return;
        }
        if self.show_queue {
            let _ = self
                .playlist_view
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_playlist_events(cx);
            return;
        }
        if key.eq_ignore_ascii_case("p") && event.keystroke.modifiers.alt {
            self.toggle_pip(window, cx);
            return;
        }
        match key {
            "space" | "p" | "k" => self.toggle_play(cx),
            "left" => self.seek_by(if event.keystroke.modifiers.shift { -1.0 } else { -5.0 }, cx),
            "right" => self.seek_by(if event.keystroke.modifiers.shift { 1.0 } else { 5.0 }, cx),
            "up" => self.set_volume(0.05, cx),
            "down" => self.set_volume(-0.05, cx),
            "m" => self.toggle_mute(cx),
            "n" | "pagedown" => self.next_media(cx),
            "b" | "pageup" => self.prev_media(cx),
            "f" | "f11" => window.toggle_fullscreen(),
            "o" => self.open_file(cx),
            "t" => self.open_source_dialog(cx),
            "l" => self.toggle_queue(cx),
            "v" => self.notice = Some("Screenshots are not wired on Wayland yet".into()),
            "escape" => {
                self.show_open_dialog = false;
                self.show_magnet = false;
                self.magnet_session.cancel();
                self.show_queue = false;
                self.notice = None;
                self.error = None;
            }
            "q" => self.quit(window, cx),
            "?" => {
                self.notice = Some(
                    "Space play/pause · ←/→ seek · ↑/↓ volume · O open · T magnet · L queue · Alt+P PiP"
                        .into(),
                )
            }
            _ => {}
        }
        cx.notify();
    }

    fn poll_playback(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(playback) = &self.playback {
            if let Some(frame) = playback.try_recv_frame() {
                self.video_size = Some((frame.width as f32, frame.height as f32));
                self.image = frame_to_image(&frame);
                self.sync_pip_video(cx);
            }
        }
        let live = self.playback.is_some() && !self.paused;
        if live {
            window.request_animation_frame();
        }
        let finished = self
            .playback
            .as_ref()
            .map(|playback| !self.paused && playback.eof_reached())
            .unwrap_or(false);
        if finished && !self.settings.loop_file {
            self.advance_next();
        }
        if self.playback.is_some() && self.last_session_save.elapsed() >= Duration::from_secs(10) {
            self.remember_current();
        }
    }

    fn video_element(&self) -> AnyElement {
        if let (Some(image), Some(_)) = (&self.image, self.video_size) {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    img(ImageSource::Render(image.clone()))
                        .object_fit(ObjectFit::Contain)
                        .size_full(),
                )
                .into_any_element();
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(10.0))
            .bg(rgb(0x000000))
            .child(
                div()
                    .text_size(px(20.0))
                    .text_color(rgb(TEXT))
                    .child("Nova Player"),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(rgb(MUTED))
                    .child("Open a file, playlist, or magnet link to begin"),
            )
            .into_any_element()
    }

    fn button(
        &self,
        id: &'static str,
        label: &'static str,
        cx: &mut Context<Self>,
        action: fn(&mut Self, &mut Context<Self>),
    ) -> impl IntoElement {
        div()
            .id(id)
            .h(px(28.0))
            .px(px(10.0))
            .rounded_md()
            .bg(rgb(PANEL))
            .border_1()
            .border_color(rgb(BORDER))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(11.5))
            .text_color(rgb(TEXT))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(0x2a2a32)))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                action(this, cx);
                cx.notify();
            }))
            .child(label)
    }

    fn resume_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let session = self
            .resume_prompt
            .as_ref()
            .map(|p| p.session)
            .unwrap_or(false);
        let position = self
            .resume_prompt
            .as_ref()
            .map(|p| p.position)
            .unwrap_or(0.0);
        div()
            .absolute()
            .inset_0()
            .bg(rgba(0x000000b4))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(420.0))
                    .p(px(18.0))
                    .bg(rgb(SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .rounded_lg()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(if session {
                                "Resume last playback?"
                            } else {
                                "Resume this file?"
                            }),
                    )
                    .child(div().text_size(px(11.5)).text_color(rgb(MUTED)).child(
                        if position > 5.0 {
                            format!("Saved position: {}s", position.round())
                        } else {
                            "A previous session is available.".to_owned()
                        },
                    ))
                    .child(
                        div()
                            .flex()
                            .gap(px(8.0))
                            .child(self.button("resume-yes", "Resume", cx, |this, cx| {
                                this.resume_from_saved(cx)
                            }))
                            .child(self.button("resume-no", "Start over", cx, |this, cx| {
                                this.start_over(cx)
                            })),
                    ),
            )
    }

    fn top_bar(&self) -> impl IntoElement {
        div()
            .h(px(38.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .px(px(12.0))
            .bg(rgb(SURFACE))
            .border_b_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .flex_1()
                    .overflow_hidden()
                    .text_size(px(12.5))
                    .child(self.title.clone()),
            )
            .when(self.torrent_status.is_some(), |this| {
                this.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(rgb(ACCENT))
                        .child(self.torrent_status.clone().unwrap_or_default()),
                )
            })
    }

    fn bottom_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let position = self
            .playback
            .as_ref()
            .map(Playback::position)
            .unwrap_or(0.0);
        let duration = self
            .playback
            .as_ref()
            .map(Playback::duration)
            .unwrap_or(0.0);
        let fraction = if duration > 0.0 {
            (position / duration).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        div()
            .h(px(48.0))
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .bg(rgb(SURFACE))
            .border_t_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(rgb(MUTED))
                    .child(format_time(position)),
            )
            .child(
                div()
                    .flex_1()
                    .h(px(6.0))
                    .rounded_full()
                    .bg(rgb(0x31313a))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, window, cx| {
                            let width = f32::from(window.bounds().size.width) - 24.0;
                            if width > 0.0 {
                                let fraction =
                                    (f32::from(event.position.x) / width).clamp(0.0, 1.0);
                                this.seek_fraction(f64::from(fraction), cx);
                            }
                        }),
                    )
                    .child(
                        div()
                            .h(px(6.0))
                            .w(relative(fraction))
                            .rounded_full()
                            .bg(rgb(ACCENT)),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(rgb(MUTED))
                    .child(format_time(duration)),
            )
            .child(
                div()
                    .id("pip")
                    .h(px(28.0))
                    .px(px(10.0))
                    .rounded_md()
                    .bg(rgb(PANEL))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.5))
                    .text_color(rgb(TEXT))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(0x2a2a32)))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.toggle_pip(window, cx);
                        cx.notify();
                    }))
                    .child("PiP"),
            )
            .child(self.button("queue", "Queue", cx, |this, cx| this.toggle_queue(cx)))
            .child(self.button("open", "Open", cx, |this, cx| this.open_file(cx)))
    }
}

impl Render for LinuxPlayer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.focused_once {
            window.focus(&self.focus);
            self.focused_once = true;
        }
        self.poll_torrent(window);
        if self.show_magnet {
            self.sync_magnet_view(cx);
        }
        self.drain_open_dialog_events(cx);
        self.drain_magnet_events(cx);
        self.drain_playlist_events(cx);
        self.drain_pip_events(window, cx);
        self.drain_smtc(window, cx);
        self.sync_smtc();
        self.poll_playback(window, cx);
        if self.title.as_ref() != self.last_title {
            window.set_window_title(&format!("{} - Nova Player", self.title));
            self.last_title = self.title.to_string();
        }
        if self.pip_open {
            let transport = self.current_transport();
            self.pip_view
                .update(cx, |view, cx| view.set_transport(transport, cx));
        }
        let cue = if self.settings.subtitles {
            self.subtitles.as_ref().and_then(|subs| {
                self.playback
                    .as_ref()
                    .and_then(|playback| subs.active(playback.position()).map(str::to_owned))
            })
        } else {
            None
        };
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(0x0b0b0c))
            .text_color(rgb(TEXT))
            .font_family(FONT)
            .text_size(px(13.0))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::handle_key))
            .child(self.top_bar())
            .child(div().flex_1().relative().child(self.video_element()))
            .when_some(cue, |this, cue| {
                this.child(
                    div()
                        .absolute()
                        .left(px(0.0))
                        .right(px(0.0))
                        .bottom(px(64.0))
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .max_w(relative(0.9))
                                .px(px(8.0))
                                .py(px(3.0))
                                .bg(rgba(0x000000cc))
                                .rounded_md()
                                .text_size(px(16.0))
                                .child(cue),
                        ),
                )
            })
            .child(self.bottom_bar(cx))
            .when_some(self.error.clone(), |this, error| {
                this.child(
                    div()
                        .absolute()
                        .left(px(16.0))
                        .right(px(16.0))
                        .top(px(48.0))
                        .p(px(10.0))
                        .bg(rgb(0x2a1518))
                        .border_1()
                        .border_color(rgb(DANGER))
                        .rounded_md()
                        .text_size(px(11.5))
                        .text_color(rgb(DANGER))
                        .child(error),
                )
            })
            .when_some(self.notice.clone(), |this, notice| {
                this.child(
                    div()
                        .absolute()
                        .left(px(16.0))
                        .right(px(16.0))
                        .bottom(px(56.0))
                        .p(px(8.0))
                        .bg(rgb(PANEL))
                        .border_1()
                        .border_color(rgb(BORDER))
                        .rounded_md()
                        .text_size(px(11.0))
                        .text_color(rgb(MUTED))
                        .child(notice),
                )
            })
            .when(self.resume_prompt.is_some(), |this| {
                this.child(self.resume_modal(cx))
            })
            .when(self.show_open_dialog, |this| {
                this.child(centered_modal(self.open_dialog_view.clone(), 620.0, 0.86))
            })
            .when(self.show_magnet, |this| {
                this.child(centered_modal(self.magnet_view.clone(), 460.0, 0.86))
            })
            .when(self.show_queue, |this| {
                this.child(centered_modal(self.playlist_view.clone(), 760.0, 0.82))
            })
    }
}

fn centered_modal(child: impl IntoElement, width: f32, height: f32) -> impl IntoElement {
    div()
        .absolute()
        .inset_0()
        .bg(rgba(0x000000b4))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .w(px(width))
                .max_w(relative(0.94))
                .h(relative(height))
                .max_h(relative(0.9))
                .bg(rgb(SURFACE))
                .border_1()
                .border_color(rgb(BORDER))
                .rounded_lg()
                .overflow_hidden()
                .occlude()
                .child(child),
        )
}

fn format_time(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "0:00".to_owned();
    }
    let total = seconds.round() as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

fn entry_label(path: &Path) -> String {
    let text = path.to_string_lossy();
    if text.contains("://") {
        return "Stream".into();
    }
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("Nova Player")
        .to_owned()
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

pub fn run() {
    crate::diag::init();
    crate::runtime::prepend_bundled_tools_to_path();

    let guard = match crate::single_instance::acquire("nova-player") {
        Ok(crate::single_instance::Instance::First(guard)) => Some(guard),
        Ok(crate::single_instance::Instance::AlreadyRunning) => {
            crate::diag::warn("another Nova player is already running");
            return;
        }
        Ok(crate::single_instance::Instance::AlreadyStarting) => {
            crate::diag::warn("another Nova player is still starting");
            return;
        }
        Err(error) => {
            crate::diag::warn(format_args!(
                "single-instance check failed, continuing as primary: {error}"
            ));
            None
        }
    };

    let settings = Settings::load();
    let window_state = WindowState::load();
    Application::new().run(move |cx: &mut App| {
        let bounds = if let Some(rect) = window_state.main.normal_bounds {
            let (x, y, w, h) = rect.to_logical(window_state.main.dpi_scale);
            let rect = Bounds {
                origin: point(px(x), px(y)),
                size: size(px(w), px(h)),
            };
            match window_state.main.display_state {
                DisplayState::Normal => WindowBounds::Windowed(rect),
                DisplayState::Maximized => WindowBounds::Maximized(rect),
                DisplayState::Fullscreen => WindowBounds::Fullscreen(rect),
            }
        } else {
            WindowBounds::centered(size(px(1280.0), px(760.0)), cx)
        };
        let options = WindowOptions {
            window_bounds: Some(bounds),
            titlebar: Some(TitlebarOptions {
                title: Some("Nova Player".into()),
                appears_transparent: false,
                ..Default::default()
            }),
            app_id: Some("nova-player".into()),
            window_background: WindowBackgroundAppearance::Opaque,
            window_min_size: Some(size(px(640.0), px(400.0))),
            ..Default::default()
        };
        cx.open_window(options, move |window, cx| {
            let view = cx.new(|cx| LinuxPlayer::new(cx, settings, window_state));
            let focus = view.read(cx).focus.clone();
            window.focus(&focus);
            view
        })
        .expect("open Nova Player window");
        cx.activate(true);
    });
    drop(guard);
}

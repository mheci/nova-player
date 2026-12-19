//! Native Wayland/KDE/Hyprland GPUI front end.
//!
//! The Windows host owns Win32 chrome, SMTC and the tray. This host shares the
//! player core and the host-driven views, using GPUI's Wayland backend
//! (fractional scale, viewporter, xdg-decoration and activation) and MPRIS for
//! desktop media controls.

use std::collections::{BTreeMap, BTreeSet};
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

use crate::ass_layout::RenderTarget;
use crate::bookmarks::BookmarkStore;
use crate::command_palette::{CommandPayload, CommandRegistry};
use crate::credentials::CredentialStore;
use crate::engine::{TrackSelection, VideoFrame};
use crate::first_run::FLOW_VERSION as FIRST_RUN_VERSION;
use crate::keymap::Action as KeymapAction;
use crate::library::{self, LocalMetadata, MediaKind};
use crate::library_collections::CollectionLibrary;
use crate::library_ui::BrowserItem;
use crate::library_worker::{
    self, Command as LibraryCommand, Event as LibraryWorkerEvent, LibraryEntry, LibraryWorker,
};
use crate::magnet_ui::{MagnetConfig, MagnetId, MagnetSession, TorrentMetadata};
use crate::media_info_panel::MediaDetails;
use crate::media_keys::MediaCommand;
use crate::mini_player::TransportState;
use crate::native_subtitle_bridge::NativeSubtitleBridge;
use crate::nfo_writer::{self, nfo_path_for_media};
use crate::playback::Playback;
use crate::playback_session::QueueItem;
use crate::playlist_io::{self, M3uEntry};
use crate::probe;
use crate::provider_config::{self, KeyPresence, Provider, ProviderConfig, TestErrorKind};
use crate::screenshot_gallery::{self, ScanLimits};
use crate::settings::Settings;
use crate::settings_ui::PathKind;
use crate::smart_playlists::{self, SmartItem, SmartPlaylist, WatchMetadata};
use crate::subtitle_service::{self, Candidate};
use crate::torrent::{self, TorrentResolved, TorrentServer};
use crate::track_model::SubtitleChoice;
use crate::ui_about::{AboutEvent, AboutInfo, AboutView};
use crate::ui_ass::{AssFrame, AssOverlay};
use crate::ui_bookmarks::{BookmarksEvent, BookmarksView};
use crate::ui_collections::{CollectionsEvent, CollectionsView};
use crate::ui_command_palette::{CommandPaletteView, PaletteEvent};
use crate::ui_continue_watching::{ContinueEvent, ContinueWatchingView};
use crate::ui_first_run::{FirstRunEvent, FirstRunView};
use crate::ui_frame_pump::FramePump;
use crate::ui_library::{LibraryEvent, LibraryView};
use crate::ui_magnet::{MagnetEvent, MagnetPhase, MagnetView};
use crate::ui_media_tools::{MediaToolsEvent, MediaToolsView, ScreenshotPlan};
use crate::ui_metadata_edit::{MetadataEditEvent, MetadataEditView};
use crate::ui_mini::{MiniEvent, MiniView};
use crate::ui_open_dialog::{OpenDialogEvent, OpenDialogView, ValidationRequest};
use crate::ui_pip::PipVideo;
use crate::ui_playlist::{PlaylistEvent, PlaylistView};
use crate::ui_playlist_save::{
    ImportSummary, PlaylistDialogMode, PlaylistFormat, PlaylistSaveEvent, PlaylistSaveView,
};
use crate::ui_provider_config::{ProviderConfigView, ProviderEvent};
use crate::ui_settings::{SettingsEvent, SettingsView};
use crate::ui_smart_rules::{PreviewCounts, SmartRuleEvent, SmartRulesView};
use crate::ui_smb_browser::{SmbBrowserEvent, SmbBrowserView};
use crate::ui_subtitle_search::{SubtitleSearchEvent, SubtitleSearchView};
use crate::ui_subtitle_sync::{SubtitleSyncEvent, SubtitleSyncView};
use crate::ui_track_menu::{TrackMenuEvent, TrackMenuView, TrackRowKind};
use crate::ui_upnp_browser::{UpnpBrowserEvent, UpnpBrowserView};
use crate::video_adjust::VideoAdjustments;
use crate::watch_state_ui::{ListOptions, WatchEntry, DEFAULT_LIST_CAP};
use crate::window_state::{DisplayState, Rect, WindowState};

use crate::palette::*;
const FONT: &str = "Geist";
const HELP_TEXT: &str = "Space play/pause · ←/→ seek · ↑/↓ volume · O open · T source · L queue · A tracks · J bookmarks · C subtitles · Y sync · R collections · Shift+R smart rules · H continue · I library · E tools · S settings · D metadata · G SMB · U UPnP · V screenshot · F1 about · Ctrl+K provider keys · Ctrl+S save playlist · Ctrl+O load playlist · Ctrl+Shift+P commands · Alt+P PiP";

struct ResumePrompt {
    position: f64,
    session: bool,
}

struct MagnetOpenResult {
    generation: u64,
    result: Result<TorrentResolved, String>,
}

/// Result of the portable-tarball self-update thread.
enum LinuxUpdateResult {
    UpToDate,
    Staged {
        plan: Box<crate::update_check::UpdatePlan>,
        version: String,
        staged: PathBuf,
        swapped: bool,
    },
    Error(String),
}

pub struct LinuxPlayer {
    playback: Option<Playback>,
    playing_source: Option<PathBuf>,
    image: Option<Arc<RenderImage>>,
    /// Last frame removed from the view, waiting for a render to drop its
    /// GPUI atlas entry (closing playback has no Window handle).
    retired_image: Option<Arc<RenderImage>>,
    video_size: Option<(f32, f32)>,
    /// Draws at the decoder's frame cadence instead of every compositor tick.
    frame_pump: FramePump,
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
    settings_view: Entity<SettingsView>,
    show_settings: bool,
    library_view: Entity<LibraryView>,
    show_library: bool,
    library_worker: Option<LibraryWorker>,
    library_scans_pending: usize,
    library_watched: BTreeMap<PathBuf, bool>,
    library_hidden: BTreeSet<PathBuf>,
    library_items: BTreeMap<PathBuf, BrowserItem>,
    collection_library: CollectionLibrary,
    collections_view: Entity<CollectionsView>,
    show_collections: bool,
    smart_rules_view: Entity<SmartRulesView>,
    show_smart_rules: bool,
    metadata_view: Entity<MetadataEditView>,
    metadata_path: Option<PathBuf>,
    metadata_revision: u64,
    show_metadata: bool,
    media_tools: Entity<MediaToolsView>,
    show_media_tools: bool,
    smb_browser_view: Entity<SmbBrowserView>,
    show_smb_browser: bool,
    upnp_browser_view: Entity<UpnpBrowserView>,
    show_upnp_browser: bool,
    track_menu: Entity<TrackMenuView>,
    show_track_menu: bool,
    subtitle_choice: SubtitleChoice,
    playlist_save_view: Entity<PlaylistSaveView>,
    show_playlist_save: bool,
    bookmarks_view: Entity<BookmarksView>,
    bookmark_store: BookmarkStore,
    show_bookmarks: bool,
    subtitle_sync_view: Entity<SubtitleSyncView>,
    show_subtitle_sync: bool,
    subtitle_search_view: Entity<SubtitleSearchView>,
    show_subtitle_search: bool,
    continue_watching: Entity<ContinueWatchingView>,
    show_continue: bool,
    palette: Entity<CommandPaletteView>,
    about: Entity<AboutView>,
    show_about: bool,
    update_rx: Option<Receiver<LinuxUpdateResult>>,
    update_plan: Option<crate::update_check::UpdatePlan>,
    first_run_view: Entity<FirstRunView>,
    show_first_run: bool,
    provider_config: ProviderConfig,
    provider_view: Entity<ProviderConfigView>,
    show_providers: bool,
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
    native_subtitles: NativeSubtitleBridge,
    ass_overlay: Entity<AssOverlay>,
    smtc: Option<crate::smtc::Smtc>,
    last_smtc_sync: Instant,
    power: crate::app_power_features::AppPowerController,
}

impl Focusable for LinuxPlayer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl LinuxPlayer {
    pub fn new(cx: &mut Context<Self>, settings: Settings, window_state: WindowState) -> Self {
        let open_dialog_view = cx.new(|_| OpenDialogView::new());
        let keymap = settings.keymap();
        let settings_view = cx.new(|_| SettingsView::new(&settings, &keymap));
        let library_view = cx.new(|_| LibraryView::new(settings.library_folders.clone()));
        let collection_library: CollectionLibrary = settings
            .extras
            .get("collections")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default();
        let collections_view = cx.new(|_| CollectionsView::new());
        let smart_rules_view = cx.new(|_| SmartRulesView::new(SmartPlaylist::default()));
        let metadata_view = cx.new(|_| MetadataEditView::new(LocalMetadata::default(), 0));
        let media_tools = cx.new(MediaToolsView::new);
        let smb_browser_view = cx.new(|_| SmbBrowserView::new());
        let upnp_browser_view = cx.new(|_| UpnpBrowserView::new());
        let track_menu = cx.new(|_| TrackMenuView::new());
        let playlist_save_view = cx.new(|_| PlaylistSaveView::new());
        let bookmarks_view = cx.new(|_| BookmarksView::new());
        let subtitle_sync_view = cx.new(|_| SubtitleSyncView::new());
        let subtitle_search_view = cx.new(|_| SubtitleSearchView::new());
        let continue_watching = cx.new(|_| ContinueWatchingView::new());
        let palette = cx.new(|_| CommandPaletteView::new());
        let about = cx.new(|cx| AboutView::new(cx, AboutInfo::new(env!("CARGO_PKG_VERSION"))));
        let first_run_view = cx
            .new(|cx| FirstRunView::new(cx, FIRST_RUN_VERSION, crate::first_run::Health::detect()));
        let first_run_marker: crate::first_run::PersistedFirstRun = settings
            .extras
            .get(crate::first_run::SETTINGS_KEY)
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default();
        let show_first_run = crate::first_run::should_run(&first_run_marker, FIRST_RUN_VERSION);
        let provider_config: ProviderConfig = settings
            .extras
            .get("provider_config")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default();
        let provider_view = cx.new(|_| ProviderConfigView::new(&provider_config));
        let ass_overlay = cx.new(|_| AssOverlay::new());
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
            retired_image: None,
            video_size: None,
            frame_pump: FramePump::new(),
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
            settings_view,
            show_settings: false,
            library_view,
            show_library: false,
            library_worker: None,
            library_scans_pending: 0,
            library_watched: BTreeMap::new(),
            library_hidden: BTreeSet::new(),
            library_items: BTreeMap::new(),
            collection_library,
            collections_view,
            show_collections: false,
            smart_rules_view,
            show_smart_rules: false,
            metadata_view,
            metadata_path: None,
            metadata_revision: 0,
            show_metadata: false,
            media_tools,
            show_media_tools: false,
            smb_browser_view,
            show_smb_browser: false,
            upnp_browser_view,
            show_upnp_browser: false,
            track_menu,
            show_track_menu: false,
            subtitle_choice: SubtitleChoice::Off,
            playlist_save_view,
            show_playlist_save: false,
            bookmarks_view,
            bookmark_store: BookmarkStore::new(),
            show_bookmarks: false,
            subtitle_sync_view,
            show_subtitle_sync: false,
            subtitle_search_view,
            show_subtitle_search: false,
            continue_watching,
            show_continue: false,
            palette,
            about,
            show_about: false,
            update_rx: None,
            update_plan: None,
            first_run_view,
            show_first_run,
            provider_config,
            provider_view,
            show_providers: false,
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
            native_subtitles: NativeSubtitleBridge::new(),
            ass_overlay,
            smtc,
            last_smtc_sync: Instant::now(),
            power: crate::app_power_features::AppPowerController::new(),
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
        self.retired_image = self.image.take();
        self.video_size = None;
        self.frame_pump.reset();
        self.subtitles = None;
        self.subtitle_choice = SubtitleChoice::Off;
        self.show_track_menu = false;
        self.power.reset_media_state();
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
                .filter(|position| {
                    *position > 5.0
                        && (!crate::engine::rust_backend_selected_for(
                            path,
                            !self.settings.audio_disabled(),
                        ) || crate::playback::resume_allowed(path, *position, &self.settings))
                })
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
        self.native_subtitles.open_media(path);
        self.resume_prompt = None;
        self.error = None;
        self.notice = None;
        match Playback::open(path, &self.settings, None, start) {
            Ok(mut playback) => {
                if playback.backend() == "Rust" {
                    let mut changed = false;
                    if (self.settings.speed - playback.speed()).abs() > 1e-6 {
                        self.settings.speed = playback.speed();
                        self.notice = Some(crate::engine::RUST_SPEED_NOTICE.into());
                        changed = true;
                    }
                    if self.settings.smooth_motion != crate::display::SmoothMotion::Off {
                        self.settings.smooth_motion = crate::display::SmoothMotion::Off;
                        self.notice = Some(crate::engine::RUST_SMOOTH_MOTION_NOTICE.into());
                        changed = true;
                    }
                    if changed {
                        self.settings.save();
                    }
                }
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
        self.close_overlays();
        self.show_open_dialog = true;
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
        self.close_overlays();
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
        let show = !self.show_queue;
        self.close_overlays();
        self.show_queue = show;
        if show {
            self.feed_queue(cx);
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
                PlaylistEvent::SaveAs => self.open_playlist_save_dialog(cx),
                PlaylistEvent::Load => self.open_playlist_load_dialog(cx),
                PlaylistEvent::Close => self.show_queue = false,
                _ => {}
            }
        }
    }

    fn close_overlays(&mut self) {
        self.show_open_dialog = false;
        self.show_magnet = false;
        self.show_queue = false;
        self.show_settings = false;
        self.show_library = false;
        self.show_metadata = false;
        self.show_media_tools = false;
        self.show_smb_browser = false;
        self.show_upnp_browser = false;
        self.show_track_menu = false;
        self.show_playlist_save = false;
        self.show_bookmarks = false;
        self.show_subtitle_sync = false;
        self.show_subtitle_search = false;
        self.show_collections = false;
        self.show_smart_rules = false;
        self.show_continue = false;
        self.show_about = false;
        self.show_providers = false;
    }

    // ---- settings panel ------------------------------------------------------

    fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.close_overlays();
        let keymap = self.settings.keymap();
        self.settings_view.update(cx, |view, cx| {
            view.set_keymap(&keymap);
            cx.notify();
        });
        self.show_settings = true;
        self.feed_provider_presence(cx);
        cx.notify();
    }

    fn drain_settings_events(&mut self, cx: &mut Context<Self>) {
        let events = self.settings_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                SettingsEvent::Apply(settings, keymap) => {
                    let subtitles_enabled = self.settings.subtitles;
                    self.settings = settings;
                    self.settings.keyboard_overrides = Settings::export_keyboard_overrides(&keymap);
                    if subtitles_enabled && !self.settings.subtitles {
                        self.subtitles = None;
                        let generation = self.native_subtitles.generation();
                        let _ = self.native_subtitles.clear(generation);
                        self.subtitle_choice = SubtitleChoice::Off;
                    }
                    if let Some(playback) = &mut self.playback {
                        playback.set_volume(self.settings.volume);
                        playback.set_muted(self.settings.muted);
                    }
                    self.library_view.update(cx, |view, cx| {
                        view.set_sources(self.settings.library_folders.clone());
                        cx.notify();
                    });
                    self.settings.save();
                    self.settings_view
                        .update(cx, |view, _| view.set_keymap(&keymap));
                    self.notice = Some("Settings applied".into());
                }
                SettingsEvent::Reset => {
                    let defaults = Settings::default();
                    self.settings = defaults.clone();
                    self.settings.save();
                    self.settings_view =
                        cx.new(|_| SettingsView::new(&defaults, &defaults.keymap()));
                    self.notice = Some("Settings reset to defaults".into());
                }
                SettingsEvent::Close => self.show_settings = false,
                SettingsEvent::ConfigureCredential(id) => {
                    if Self::provider_for_row(&id).is_some() {
                        self.open_provider_config(cx);
                    } else {
                        self.notice =
                            Some("Credential editing is not connected for this row.".into());
                    }
                }
                SettingsEvent::ClearCredential(id) => match Self::provider_for_row(&id) {
                    Some(provider) => match CredentialStore.delete(provider.credential_target()) {
                        Ok(()) => {
                            self.feed_provider_presence(cx);
                            self.notice = Some(format!("{} key removed", provider.label()).into());
                        }
                        Err(error) => {
                            self.error = Some(format!("Could not remove key: {error}").into());
                        }
                    },
                    None => {
                        self.notice =
                            Some("Credential editing is not connected for this row.".into());
                    }
                },
                SettingsEvent::OpenPath { id, kind } => {
                    let picked = match kind {
                        PathKind::File | PathKind::Any => {
                            crate::file_dialogs::open_file("Choose a file", &[])
                        }
                        PathKind::Dir => crate::file_dialogs::open_folder("Choose a folder"),
                    };
                    if let Some(path) = picked {
                        let text = path.to_string_lossy().into_owned();
                        self.settings_view.update(cx, |view, cx| {
                            view.set_row_path(&id, &text);
                            cx.notify();
                        });
                    }
                }
            }
        }
    }

    // ---- library -------------------------------------------------------------

    fn open_library(&mut self, cx: &mut Context<Self>) {
        self.close_overlays();
        self.show_library = true;
        self.library_view.update(cx, |view, cx| {
            view.set_sources(self.settings.library_folders.clone());
            cx.notify();
        });
        if self.library_worker.is_none() {
            self.start_library(cx);
        }
        cx.notify();
    }

    fn start_library(&mut self, cx: &mut Context<Self>) {
        if !self.settings.library_enabled {
            self.library_view.update(cx, |view, _| {
                view.set_error(Some("Library is disabled in settings.".into()));
            });
            return;
        }
        let worker = match LibraryWorker::spawn(library_worker::db_path(), &self.settings) {
            Ok(worker) => worker,
            Err(error) => {
                self.library_view.update(cx, |view, _| {
                    view.set_error(Some(format!("Could not start library worker: {error}")));
                });
                return;
            }
        };
        self.library_worker = Some(worker);
        if !self.send_library_command(LibraryCommand::Load, cx) {
            return;
        }
        for path in self.settings.library_folders.clone() {
            self.scan_library_path(path, cx);
        }
    }

    fn send_library_command(&mut self, command: LibraryCommand, cx: &mut Context<Self>) -> bool {
        let result = self
            .library_worker
            .as_ref()
            .map(|worker| worker.send(command));
        match result {
            Some(Ok(())) => true,
            Some(Err(error)) => {
                let message = match error {
                    std::sync::mpsc::TrySendError::Full(_) => "Library command queue is full.",
                    std::sync::mpsc::TrySendError::Disconnected(_) => "Library worker stopped.",
                };
                self.library_view.update(cx, |view, _| {
                    view.set_error(Some(message.into()));
                });
                false
            }
            None => {
                self.library_view.update(cx, |view, _| {
                    view.set_error(Some("Library worker is not running.".into()));
                });
                false
            }
        }
    }

    fn scan_library_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.send_library_command(LibraryCommand::Scan(path), cx) {
            self.library_scans_pending = self.library_scans_pending.saturating_add(1);
            self.library_view.update(cx, |view, _| {
                view.set_error(None);
                view.set_loading(true);
            });
        }
    }

    fn poll_library(&mut self, cx: &mut Context<Self>) {
        loop {
            let event = match self.library_worker.as_ref().map(|worker| worker.try_recv()) {
                Some(Ok(event)) => event,
                Some(Err(TryRecvError::Empty)) | None => return,
                Some(Err(TryRecvError::Disconnected)) => {
                    self.library_worker = None;
                    self.library_view.update(cx, |view, _| {
                        view.set_loading(false);
                        view.set_error(Some("Library worker stopped.".into()));
                    });
                    return;
                }
            };
            self.apply_library_worker_event(event, cx);
        }
    }

    fn library_browser_item(&self, entry: &LibraryEntry) -> BrowserItem {
        let watched = self
            .library_watched
            .get(&entry.item.path)
            .copied()
            .unwrap_or(entry.watched);
        BrowserItem::new(entry.item.clone(), watched, entry.last_played_at)
    }

    fn apply_library_worker_event(&mut self, event: LibraryWorkerEvent, cx: &mut Context<Self>) {
        match event {
            LibraryWorkerEvent::Started => self.library_view.update(cx, |view, _| {
                view.set_error(None);
                view.set_loading(true);
            }),
            LibraryWorkerEvent::Progress { found, indexed } => {
                self.library_view.update(cx, |view, _| {
                    view.set_progress(Some((indexed, found)));
                })
            }
            LibraryWorkerEvent::ItemIndexed { entry } => {
                let entry = *entry;
                self.library_watched
                    .entry(entry.item.path.clone())
                    .or_insert(entry.watched);
                if self.library_hidden.contains(&entry.item.path) {
                    return;
                }
                let poster = entry.poster.clone();
                let item = self.library_browser_item(&entry);
                self.library_items
                    .insert(item.item.path.clone(), item.clone());
                self.library_view.update(cx, |view, _| {
                    view.set_error(None);
                    view.upsert_item(item, poster);
                });
            }
            LibraryWorkerEvent::Snapshot(entries) => {
                for entry in &entries {
                    self.library_watched
                        .entry(entry.item.path.clone())
                        .or_insert(entry.watched);
                }
                let mut artwork = BTreeMap::new();
                let items: Vec<_> = entries
                    .iter()
                    .filter(|entry| !self.library_hidden.contains(&entry.item.path))
                    .map(|entry| {
                        if let Some(poster) = &entry.poster {
                            artwork.insert(entry.item.path.clone(), poster.clone());
                        }
                        self.library_browser_item(entry)
                    })
                    .collect();
                self.library_scans_pending = 0;
                self.library_items = items
                    .iter()
                    .map(|item| (item.item.path.clone(), item.clone()))
                    .collect();
                self.library_view.update(cx, |view, _| {
                    view.set_items(items);
                    view.set_artwork(artwork);
                    view.set_progress(None);
                    view.set_loading(false);
                    view.set_error(None);
                });
                if self.show_collections {
                    self.feed_collections(cx);
                }
                if self.show_continue {
                    self.feed_continue_watching(cx);
                }
            }
            LibraryWorkerEvent::Finished { stats } => {
                self.library_scans_pending = 0;
                self.library_view.update(cx, |view, _| {
                    view.set_progress(None);
                    view.set_loading(false);
                });
                if stats.found == 0 {
                    self.notice = Some("Library folder has no media files.".into());
                }
            }
            LibraryWorkerEvent::Failed { message } => {
                self.library_scans_pending = 0;
                self.library_view.update(cx, |view, _| {
                    view.set_loading(false);
                    view.set_error(Some(message.clone()));
                });
            }
            LibraryWorkerEvent::Cancelled => {
                self.library_scans_pending = 0;
                self.library_view.update(cx, |view, _| {
                    view.set_loading(false);
                    view.set_progress(None);
                });
                self.notice = Some("Library scan cancelled".into());
            }
            LibraryWorkerEvent::ItemEnriched { .. }
            | LibraryWorkerEvent::EnrichProgress { .. }
            | LibraryWorkerEvent::EnrichFinished { .. } => {}
        }
        cx.notify();
    }

    fn drain_library_view_events(&mut self, cx: &mut Context<Self>) {
        let events = self.library_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                LibraryEvent::Play(paths) => {
                    if !paths.is_empty() {
                        self.start_queue(paths);
                        self.show_library = false;
                    }
                }
                LibraryEvent::Scan(path) => self.scan_library_path(path, cx),
                LibraryEvent::ScanAll => {
                    for path in self.settings.library_folders.clone() {
                        self.scan_library_path(path, cx);
                    }
                }
                LibraryEvent::CancelScan => {
                    if self.send_library_command(LibraryCommand::Cancel, cx) {
                        self.library_scans_pending = 0;
                        self.library_view.update(cx, |view, _| {
                            view.set_loading(false);
                            view.set_progress(None);
                        });
                        self.notice = Some("Library scan cancelled".into());
                    }
                }
                LibraryEvent::ToggleWatched(paths) => {
                    let watched = self
                        .library_view
                        .update(cx, |view, _| view.next_watched_state(&paths));
                    for path in &paths {
                        self.library_watched.insert(path.clone(), watched);
                    }
                    self.library_view
                        .update(cx, |view, _| view.set_watched(&paths, watched));
                    self.notice = Some("Watch state changed for this session only.".into());
                }
                LibraryEvent::RefreshMetadata(paths) => {
                    self.open_metadata_editor(paths.into_iter().next(), cx)
                }
                LibraryEvent::Match(_) => {
                    self.notice = Some("Metadata matching is not connected in this build.".into());
                }
                LibraryEvent::Reveal(path) => {
                    let parent = path.parent().unwrap_or(Path::new("/"));
                    if let Err(error) = open_external(parent) {
                        self.notice = Some(error.into());
                    }
                }
                LibraryEvent::Remove(paths) => {
                    if paths.is_empty() {
                        continue;
                    }
                    self.library_hidden.extend(paths.iter().cloned());
                    self.library_view
                        .update(cx, |view, _| view.remove_paths(&paths));
                    self.notice =
                        Some("Hidden from the library view; files were not deleted.".into());
                }
                LibraryEvent::ManageSources => {
                    let Some(path) = crate::file_dialogs::open_folder("Add a library folder")
                    else {
                        continue;
                    };
                    if !add_library_folder(&mut self.settings.library_folders, path.clone()) {
                        self.notice = Some("Library folder already added.".into());
                        continue;
                    }
                    self.settings.library_enabled = true;
                    self.settings.save();
                    self.library_view.update(cx, |view, cx| {
                        view.set_sources(self.settings.library_folders.clone());
                        cx.notify();
                    });
                    if self.library_worker.is_none() {
                        self.start_library(cx);
                    } else {
                        self.scan_library_path(path, cx);
                    }
                    self.notice = Some("Library folder added.".into());
                }
                LibraryEvent::Close => self.show_library = false,
            }
        }
        cx.notify();
    }

    // ---- collections and smart playlists -------------------------------------

    fn library_browser_items(&self) -> Vec<BrowserItem> {
        self.library_items
            .values()
            .map(|stored| {
                BrowserItem::new(
                    stored.item.clone(),
                    self.library_watched
                        .get(&stored.item.path)
                        .copied()
                        .unwrap_or(stored.watched),
                    stored.last_played,
                )
            })
            .collect()
    }

    fn smart_library_items(&self) -> Vec<SmartItem> {
        self.library_browser_items()
            .into_iter()
            .map(|browser| {
                SmartItem::from_library(
                    &browser.item,
                    WatchMetadata {
                        watched: browser.watched,
                        last_played: browser.last_played.map(|value| value as i64),
                        ..WatchMetadata::default()
                    },
                )
            })
            .collect()
    }

    fn save_collection_library(&mut self) {
        match serde_json::to_value(&self.collection_library) {
            Ok(value) => {
                self.settings.extras.insert("collections".into(), value);
                self.settings.save();
            }
            Err(error) => {
                self.error = Some(format!("Could not persist collections: {error}").into())
            }
        }
    }

    fn feed_collections(&mut self, cx: &mut Context<Self>) {
        let collections = self.collection_library.collections().to_vec();
        let items = self.library_browser_items();
        let selected = self.collections_view.read(cx).selected_collection();
        let members = selected
            .and_then(|id| self.collection_library.get(id))
            .map(|collection| collection.items.clone())
            .unwrap_or_default();
        self.collections_view.update(cx, |view, cx| {
            view.set_collections(collections);
            view.set_library_items(items);
            if let Some(id) = selected {
                view.select(id);
                view.set_collection_items(id, members);
            }
            cx.notify();
        });
    }

    fn open_collections(&mut self, cx: &mut Context<Self>) {
        if !self.settings.library_enabled {
            self.notice = Some("Library is disabled in settings.".into());
            return;
        }
        self.close_overlays();
        if self.library_worker.is_none() {
            self.start_library(cx);
        }
        self.feed_collections(cx);
        self.show_collections = true;
        cx.notify();
    }

    fn drain_collections_events(&mut self, cx: &mut Context<Self>) {
        let events = self.collections_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                CollectionsEvent::Create(name) => {
                    match self.collection_library.create(&name, "", "", "") {
                        Ok(id) => {
                            self.save_collection_library();
                            self.feed_collections(cx);
                            self.collections_view.update(cx, |view, _| view.select(id));
                        }
                        Err(error) => self.error = Some(error.into()),
                    }
                }
                CollectionsEvent::Rename { id, name } => {
                    if let Err(error) = self.collection_library.rename(id, &name) {
                        self.error = Some(error.into());
                    } else {
                        self.save_collection_library();
                        self.feed_collections(cx);
                    }
                }
                CollectionsEvent::Delete(id) => {
                    self.collection_library.delete(id);
                    self.save_collection_library();
                    self.feed_collections(cx);
                }
                CollectionsEvent::Duplicate(id) => match self.collection_library.duplicate(id) {
                    Ok(_) => {
                        self.save_collection_library();
                        self.feed_collections(cx);
                    }
                    Err(error) => self.error = Some(error.into()),
                },
                CollectionsEvent::Select(id) => {
                    let members = self
                        .collection_library
                        .get(id)
                        .map(|collection| collection.items.clone())
                        .unwrap_or_default();
                    self.collections_view.update(cx, |view, cx| {
                        view.set_collection_items(id, members);
                        cx.notify();
                    });
                }
                CollectionsEvent::AddItems { collection, paths } => {
                    for path in &paths {
                        if let Err(error) = self.collection_library.add_item(collection, path) {
                            self.error = Some(error.into());
                            break;
                        }
                    }
                    self.save_collection_library();
                    self.feed_collections(cx);
                }
                CollectionsEvent::RemoveItems { collection, paths } => {
                    for path in &paths {
                        self.collection_library.remove_item(collection, path);
                    }
                    self.save_collection_library();
                    self.feed_collections(cx);
                }
                CollectionsEvent::Reorder {
                    collection,
                    from,
                    to,
                } => {
                    if let Err(error) = self.collection_library.reorder_item(collection, from, to) {
                        self.error = Some(error.into());
                    } else {
                        self.save_collection_library();
                        self.feed_collections(cx);
                    }
                }
                CollectionsEvent::Play(paths) => {
                    if !paths.is_empty() {
                        self.start_queue(paths);
                        self.show_collections = false;
                    }
                }
                CollectionsEvent::Close => self.show_collections = false,
            }
        }
    }

    fn saved_smart_playlists(&self) -> Vec<SmartPlaylist> {
        self.settings
            .extras
            .get("smart_playlists")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default()
    }

    fn save_smart_playlist(&mut self, definition: SmartPlaylist) {
        let mut all = self.saved_smart_playlists();
        all.retain(|saved| saved.name != definition.name);
        all.push(definition);
        match serde_json::to_value(all) {
            Ok(value) => {
                self.settings.extras.insert("smart_playlists".into(), value);
                self.settings.save();
                self.notice = Some("Smart playlist saved".into());
            }
            Err(error) => {
                self.error = Some(format!("Could not persist smart playlist: {error}").into())
            }
        }
    }

    fn open_smart_rules(&mut self, cx: &mut Context<Self>) {
        if !self.settings.library_enabled {
            self.notice = Some("Library is disabled in settings.".into());
            return;
        }
        let definition = self
            .saved_smart_playlists()
            .into_iter()
            .next()
            .unwrap_or_default();
        self.close_overlays();
        if self.library_worker.is_none() {
            self.start_library(cx);
        }
        self.smart_rules_view.update(cx, |view, cx| {
            view.set_definition(definition);
            cx.notify();
        });
        self.show_smart_rules = true;
        cx.notify();
    }

    fn drain_smart_rule_events(&mut self, cx: &mut Context<Self>) {
        let events = self.smart_rules_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                SmartRuleEvent::Save(definition) => self.save_smart_playlist(definition),
                SmartRuleEvent::Preview(definition) => {
                    let items = self.smart_library_items();
                    match smart_playlists::preview(&items, &definition) {
                        Ok(result) => {
                            let counts = PreviewCounts {
                                total: result.total,
                                matched: result.matched,
                                returned: result.returned,
                            };
                            self.smart_rules_view.update(cx, |view, cx| {
                                view.set_preview(Some(counts));
                                cx.notify();
                            });
                        }
                        Err(error) => self.error = Some(error.into()),
                    }
                }
                SmartRuleEvent::Close => self.show_smart_rules = false,
                _ => {}
            }
        }
    }

    // ---- continue watching ---------------------------------------------------

    fn watch_entries(&self) -> Vec<WatchEntry> {
        self.library_browser_items()
            .into_iter()
            .map(|browser| {
                let title = browser
                    .item
                    .metadata
                    .title
                    .clone()
                    .unwrap_or_else(|| entry_label(&browser.item.path));
                WatchEntry {
                    key: browser.item.path.to_string_lossy().into_owned(),
                    title,
                    kind: browser.item.kind,
                    artwork_hint: None,
                    context: None,
                    position: self
                        .settings
                        .resume_positions
                        .get(&probe::source_key(&browser.item.path))
                        .copied()
                        .unwrap_or(0.0),
                    duration: None,
                    speed: 1.0,
                    completed: browser.watched,
                    last_played_at: browser.last_played.unwrap_or(0) as i64,
                    plays: 0,
                }
            })
            .collect()
    }

    fn open_continue_watching(&mut self, cx: &mut Context<Self>) {
        self.close_overlays();
        if self.library_worker.is_none() {
            self.start_library(cx);
        }
        self.feed_continue_watching(cx);
        self.show_continue = true;
        cx.notify();
    }

    fn feed_continue_watching(&mut self, cx: &mut Context<Self>) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let entries = self.watch_entries();
        self.continue_watching.update(cx, |view, cx| {
            view.set_entries(entries);
            view.set_options(ListOptions {
                cap: DEFAULT_LIST_CAP,
                window_secs: None,
                now,
            });
            cx.notify();
        });
    }

    fn drain_continue_events(&mut self, cx: &mut Context<Self>) {
        let events = self.continue_watching.update(cx, |view, _| view.events());
        for event in events {
            match event {
                ContinueEvent::Resume(key) => {
                    self.start_queue(vec![PathBuf::from(key)]);
                    self.show_continue = false;
                }
                ContinueEvent::OpenLibrary => self.open_library(cx),
                ContinueEvent::MarkWatched(_)
                | ContinueEvent::ResetProgress(_)
                | ContinueEvent::RemoveFromList(_) => {
                    self.notice = Some("Watch-state edits are not connected in this view.".into());
                }
                ContinueEvent::Close => self.show_continue = false,
            }
        }
    }

    // ---- command palette -----------------------------------------------------

    fn open_palette(&mut self, cx: &mut Context<Self>) {
        let mut registry = CommandRegistry::new();
        registry.set_recent_files(self.settings.recent_files.iter().map(PathBuf::from));
        registry.set_library_items(self.library_browser_items().into_iter().map(|browser| {
            (
                browser.item.path.clone(),
                browser.item.metadata.title.clone(),
            )
        }));
        self.palette.update(cx, |view, cx| {
            view.set_registry(registry);
            view.open();
            cx.notify();
        });
    }

    fn drain_palette_events(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let events = self.palette.update(cx, |view, _| view.events());
        for event in events {
            match event {
                PaletteEvent::Execute { id, payload } => {
                    self.settings.push_recent_command(&id);
                    match payload {
                        CommandPayload::Action(action) => {
                            self.dispatch_keymap_action(action, window, cx)
                        }
                        CommandPayload::RecentFile(path) | CommandPayload::LibraryItem(path) => {
                            self.start_queue(vec![path.clone()]);
                            self.settings.push_recent_file(path.to_string_lossy());
                        }
                        CommandPayload::SettingKey(_) => self.open_settings(cx),
                    }
                    self.settings.save();
                    self.palette.update(cx, |view, _| view.close());
                }
                PaletteEvent::Close => self.palette.update(cx, |view, _| view.close()),
                PaletteEvent::QueryChanged(_) => {}
            }
        }
    }

    fn dispatch_keymap_action(
        &mut self,
        action: KeymapAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            KeymapAction::PlayPause => self.toggle_play(cx),
            KeymapAction::Stop => {
                self.paused = true;
                if let Some(playback) = &mut self.playback {
                    playback.set_paused(true);
                    playback.seek(0.0);
                }
                self.remember_current();
            }
            KeymapAction::SeekBack => self.seek_by(-5.0, cx),
            KeymapAction::SeekForward => self.seek_by(5.0, cx),
            KeymapAction::SeekBackFine => self.seek_by(-1.0, cx),
            KeymapAction::SeekForwardFine => self.seek_by(1.0, cx),
            KeymapAction::VolumeUp => self.set_volume(0.05, cx),
            KeymapAction::VolumeDown => self.set_volume(-0.05, cx),
            KeymapAction::Mute => self.toggle_mute(cx),
            KeymapAction::Fullscreen => window.toggle_fullscreen(),
            KeymapAction::NextTrack => self.cycle_audio_track(true),
            KeymapAction::PreviousTrack => self.cycle_audio_track(false),
            KeymapAction::NextChapter => self.cycle_chapter(true),
            KeymapAction::PreviousChapter => self.cycle_chapter(false),
            KeymapAction::PlaylistNext => self.next_media(cx),
            KeymapAction::PlaylistPrevious => self.prev_media(cx),
            KeymapAction::LibrarySearch => self.open_library(cx),
            KeymapAction::SpeedSlower => self.set_speed_value(self.settings.speed / 1.1),
            KeymapAction::SpeedFaster => self.set_speed_value(self.settings.speed * 1.1),
            KeymapAction::SpeedNormal => self.set_speed_value(1.0),
            KeymapAction::OpenFile => self.open_file(cx),
            KeymapAction::OpenMagnet => self.open_source_dialog(cx),
            KeymapAction::ToggleQueue => self.toggle_queue(cx),
            KeymapAction::ShowHelp => self.notice = Some(HELP_TEXT.into()),
            KeymapAction::OpenSettings => self.open_settings(cx),
            KeymapAction::CloseOverlay => self.close_overlays(),
            KeymapAction::Screenshot => self.screenshot(cx),
            KeymapAction::Quit => self.quit(window, cx),
        }
        cx.notify();
    }

    fn cycle_audio_track(&mut self, forward: bool) {
        let Some(engine) = self.playback.as_ref().and_then(Playback::native) else {
            return;
        };
        let tracks = engine.audio_tracks();
        if tracks.is_empty() {
            return;
        }
        let current = match engine.selected_audio_track() {
            TrackSelection::Stream(index) => tracks
                .iter()
                .position(|track| track.index == index)
                .unwrap_or(0),
            _ => 0,
        };
        let step = if forward { 1isize } else { -1 };
        let next = (current as isize + step).rem_euclid(tracks.len() as isize) as usize;
        let selection = TrackSelection::Stream(tracks[next].index);
        if let Some(Playback::Native(engine)) = self.playback.as_mut() {
            if let Err(error) = engine.select_audio_track(selection) {
                self.error = Some(error.message.to_string().into());
            }
        }
    }

    fn cycle_chapter(&mut self, forward: bool) {
        let start = {
            let Some(engine) = self.playback.as_ref().and_then(Playback::native) else {
                return;
            };
            let chapters = engine.chapters();
            if chapters.is_empty() {
                return;
            }
            let current = engine.chapter_state().current.unwrap_or(0);
            let step = if forward { 1isize } else { -1 };
            let next = (current as isize + step).clamp(0, chapters.len() as isize - 1) as usize;
            chapters[next].start
        };
        if let Some(playback) = &mut self.playback {
            playback.seek(start);
        }
    }

    fn set_speed_value(&mut self, speed: f32) {
        let speed = speed.clamp(0.05, 16.0);
        let notice = if let Some(playback) = self.playback.as_mut() {
            crate::playback::apply_speed(playback, &mut self.settings, speed)
        } else {
            self.settings.speed = speed;
            None
        };
        if let Some(notice) = notice {
            self.notice = Some(notice.into());
        }
        self.remember_current();
    }

    // ---- about ---------------------------------------------------------------

    fn open_about(&mut self, cx: &mut Context<Self>) {
        self.close_overlays();
        self.show_about = true;
        cx.notify();
    }

    fn drain_about_events(&mut self, cx: &mut Context<Self>) {
        let events = self.about.update(cx, |view, _| view.events());
        for event in events {
            match event {
                AboutEvent::OpenReleasePage => {
                    let url = self.about.read(cx).state().info().links.releases.clone();
                    if let Err(error) = open_external(&url) {
                        self.notice = Some(error.into());
                    }
                }
                AboutEvent::OpenLink(url) => {
                    if let Err(error) = open_external(&url) {
                        self.notice = Some(error.into());
                    }
                }
                AboutEvent::CopyVersionInfo => {
                    let version = self.about.read(cx).state().info().version.clone();
                    let text = format!(
                        "Nova Player {version} | {} | {}",
                        crate::playback::backend_label(),
                        self.about.read(cx).state().status()
                    );
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                    self.notice = Some("Version information copied".into());
                }
                AboutEvent::CheckUpdates => self.start_update_check(cx),
                AboutEvent::UpdateTools => {
                    self.notice =
                        Some("Backend tools are installed by your package manager.".into());
                }
                AboutEvent::DownloadUpdate => self.start_update_check(cx),
                AboutEvent::InstallUpdate => {
                    self.notice = Some("Restart Nova to use the staged update.".into());
                }
                AboutEvent::IgnoreVersion => {
                    if let Some(plan) = self.update_plan.take() {
                        let canonical = plan.latest.canonical();
                        if !self
                            .settings
                            .update_notifications
                            .ignored_versions
                            .iter()
                            .any(|version| {
                                version.trim().trim_start_matches(['v', 'V']) == canonical
                            })
                        {
                            self.settings
                                .update_notifications
                                .ignored_versions
                                .push(canonical);
                        }
                        self.settings.save();
                        self.about.update(cx, |view, cx| {
                            view.state_mut()
                                .set_update(crate::update_notification::UpdateState::Idle);
                            cx.notify();
                        });
                    }
                }
                AboutEvent::ExportDiagnostics => {
                    self.notice = Some("Diagnostics export is not connected in this view.".into());
                }
                AboutEvent::Close => self.show_about = false,
            }
        }
    }

    /// Check, verify, stage and (for portable installs) swap the Wayland
    /// tarball. Package-managed binaries are left to the package manager.
    fn start_update_check(&mut self, cx: &mut Context<Self>) {
        if self.update_rx.is_some() {
            self.notice = Some("An update check is already running.".into());
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.update_rx = Some(rx);
        self.notice = Some("Checking for updates…".into());
        let ignored = self.settings.update_notifications.ignored_versions.clone();
        self.about.update(cx, |view, cx| {
            view.state_mut()
                .set_update(crate::update_notification::UpdateState::Checking { token: 0 });
            cx.notify();
        });
        std::thread::spawn(move || {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let current = crate::update_check::Version::current();
            let result = match crate::update_transport::check_latest(
                &current,
                crate::update_check::ReleasePreference::StableOnly,
                &ignored,
                now,
            ) {
                Ok(plan) if plan.update_available => stage_update(plan),
                Ok(_) => LinuxUpdateResult::UpToDate,
                Err(error) => LinuxUpdateResult::Error(error.to_string()),
            };
            let _ = tx.send(result);
        });
    }

    fn poll_update(&mut self, cx: &mut Context<Self>) {
        let received = self.update_rx.as_ref().map(|rx| rx.try_recv());
        match received {
            Some(Ok(LinuxUpdateResult::UpToDate)) => {
                self.update_rx = None;
                self.notice = Some("Nova is up to date.".into());
                self.about.update(cx, |view, cx| {
                    view.state_mut()
                        .set_update(crate::update_notification::UpdateState::UpToDate);
                    cx.notify();
                });
                cx.notify();
            }
            Some(Ok(LinuxUpdateResult::Staged {
                plan,
                version,
                staged,
                swapped,
            })) => {
                self.update_rx = None;
                let plan = *plan;
                self.update_plan = Some(plan.clone());
                let message = if swapped {
                    format!("Nova {version} is ready; restart to apply it.")
                } else {
                    format!(
                        "Nova {version} is staged at {}; your package manager owns the installed binary.",
                        staged.display()
                    )
                };
                crate::diag::info(format_args!("update staged: {version} (swapped={swapped})"));
                self.notice = Some(message.into());
                self.about.update(cx, move |view, cx| {
                    view.state_mut().set_update(
                        crate::update_notification::UpdateState::ReadyToInstall { plan },
                    );
                    cx.notify();
                });
                cx.notify();
            }
            Some(Ok(LinuxUpdateResult::Error(error))) => {
                self.update_rx = None;
                crate::diag::info(format_args!("update failed: {error}"));
                self.notice = Some(format!("Update failed: {error}").into());
                self.about.update(cx, |view, cx| {
                    view.state_mut()
                        .set_update(crate::update_notification::UpdateState::Error {
                            error: crate::update_check::UpdateError::Http,
                        });
                    cx.notify();
                });
                cx.notify();
            }
            Some(Err(std::sync::mpsc::TryRecvError::Empty)) => {}
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                self.update_rx = None;
            }
            None => {}
        }
    }

    // ---- first run -----------------------------------------------------------

    fn drain_first_run_events(&mut self, cx: &mut Context<Self>) {
        let events = self.first_run_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                FirstRunEvent::AddFolder => {
                    if let Some(path) = crate::file_dialogs::open_folder("Add a library folder") {
                        self.first_run_view.update(cx, |view, cx| {
                            view.add_folder(path);
                            cx.notify();
                        });
                    }
                }
                FirstRunEvent::Complete(answers) => {
                    for folder in answers.library_folders {
                        if !self.settings.library_folders.contains(&folder) {
                            self.settings.library_folders.push(folder);
                        }
                    }
                    self.settings.library_enabled = true;
                    // Native engine only.
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let marker = self
                        .first_run_view
                        .update(cx, |view, _| view.complete(now).ok())
                        .and_then(|marker| serde_json::to_value(marker).ok());
                    if let Some(value) = marker {
                        self.settings
                            .extras
                            .insert(crate::first_run::SETTINGS_KEY.into(), value);
                    }
                    self.settings.save();
                    self.library_view.update(cx, |view, cx| {
                        view.set_sources(self.settings.library_folders.clone());
                        cx.notify();
                    });
                    self.show_first_run = false;
                    self.notice = Some("Setup complete".into());
                    if self.library_worker.is_none() {
                        self.start_library(cx);
                    }
                }
                FirstRunEvent::Close => self.show_first_run = false,
                _ => {}
            }
        }
    }

    // ---- provider credentials ------------------------------------------------

    fn credential_row_id(provider: Provider) -> &'static str {
        match provider {
            Provider::Tmdb => "credential.tmdb",
            Provider::Tvdb => "credential.tvdb",
        }
    }

    fn provider_for_row(id: &str) -> Option<Provider> {
        match id {
            "credential.tmdb" => Some(Provider::Tmdb),
            "credential.tvdb" => Some(Provider::Tvdb),
            _ => None,
        }
    }

    fn credential_presence(&self, provider: Provider) -> KeyPresence {
        match CredentialStore.get(provider.credential_target()) {
            Ok(Some(secret)) => provider_config::presence_from_validation(
                provider_config::validate_key(provider, &secret),
            ),
            Ok(None) => KeyPresence::Missing,
            Err(error) => {
                crate::diag::warn(format_args!(
                    "could not read {} credential presence: {error}",
                    provider.label()
                ));
                KeyPresence::Missing
            }
        }
    }

    fn feed_provider_presence(&mut self, cx: &mut Context<Self>) {
        let presence: Vec<_> = Provider::ALL
            .iter()
            .map(|provider| (*provider, self.credential_presence(*provider)))
            .collect();
        self.provider_view.update(cx, |view, cx| {
            view.refresh_presence(presence.clone());
            cx.notify();
        });
        let rows: Vec<(String, bool)> = presence
            .into_iter()
            .map(|(provider, presence)| {
                (
                    Self::credential_row_id(provider).to_owned(),
                    presence.is_configured(),
                )
            })
            .collect();
        self.settings_view
            .update(cx, |view, _| view.refresh_credentials(rows));
    }

    fn save_provider_config(&mut self) {
        match serde_json::to_value(&self.provider_config) {
            Ok(value) => {
                self.settings.extras.insert("provider_config".into(), value);
                self.settings.save();
            }
            Err(error) => {
                self.error = Some(format!("Could not persist provider settings: {error}").into())
            }
        }
    }

    fn open_provider_config(&mut self, cx: &mut Context<Self>) {
        self.close_overlays();
        let config = self.provider_config.clone();
        self.provider_view.update(cx, |view, cx| {
            view.set_enabled(Provider::Tmdb, config.tmdb.enabled);
            view.set_enabled(Provider::Tvdb, config.tvdb.enabled);
            view.set_language(&config.tmdb.language);
            view.set_artwork_size(config.tmdb.artwork_size);
            view.set_rate_limit(config.tmdb.rate_limit);
            cx.notify();
        });
        self.feed_provider_presence(cx);
        self.show_providers = true;
        cx.notify();
    }

    fn drain_provider_events(&mut self, cx: &mut Context<Self>) {
        let events = self.provider_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                ProviderEvent::SetEnabled(provider, enabled) => {
                    self.provider_config.settings_mut(provider).enabled = enabled;
                    self.save_provider_config();
                }
                ProviderEvent::SetLanguage(language) => {
                    for provider in Provider::ALL {
                        self.provider_config.settings_mut(provider).language = language.clone();
                    }
                    self.save_provider_config();
                }
                ProviderEvent::SetArtworkSize(size) => {
                    for provider in Provider::ALL {
                        self.provider_config.settings_mut(provider).artwork_size = size;
                    }
                    self.save_provider_config();
                }
                ProviderEvent::SetRateLimitMode(mode) => {
                    for provider in Provider::ALL {
                        self.provider_config.settings_mut(provider).rate_limit = mode;
                    }
                    self.save_provider_config();
                }
                ProviderEvent::ConfigureKey(_) => {}
                ProviderEvent::ClearKey(provider) => {
                    match CredentialStore.delete(provider.credential_target()) {
                        Ok(()) => {
                            self.feed_provider_presence(cx);
                            self.notice = Some(format!("{} key removed", provider.label()).into());
                        }
                        Err(error) => {
                            self.error = Some(format!("Could not remove key: {error}").into());
                        }
                    }
                }
                ProviderEvent::SubmitKey { provider, secret } => {
                    match CredentialStore.set(provider.credential_target(), &secret) {
                        Ok(()) => {
                            self.feed_provider_presence(cx);
                            self.notice = Some(format!("{} key saved", provider.label()).into());
                        }
                        Err(error) => {
                            self.error = Some(format!("Could not save key: {error}").into());
                        }
                    }
                }
                ProviderEvent::TestConnection(provider) => {
                    self.provider_view.update(cx, |view, cx| {
                        view.set_testing(provider);
                        cx.notify();
                    });
                    let presence = self.credential_presence(provider);
                    let result = if presence.is_configured() {
                        Err(TestErrorKind::Network)
                    } else {
                        Err(TestErrorKind::Auth)
                    };
                    self.provider_view.update(cx, |view, cx| {
                        view.finish_test(provider, result);
                        cx.notify();
                    });
                    self.notice = Some(
                        "Provider connection test is not connected; only key presence was checked."
                            .into(),
                    );
                }
                ProviderEvent::Save(config) => {
                    self.provider_config = config;
                    self.save_provider_config();
                    self.notice = Some("Provider configuration saved".into());
                }
                ProviderEvent::Close => self.show_providers = false,
            }
        }
    }

    // ---- metadata editor -----------------------------------------------------

    fn open_metadata_editor(&mut self, path: Option<PathBuf>, cx: &mut Context<Self>) {
        let Some(path) = path.or_else(|| self.selected_library_path(cx)).or_else(|| {
            self.playing_source
                .clone()
                .or_else(|| self.playlist.get(self.playlist_index).cloned())
        }) else {
            self.notice = Some("Select a library item to edit its metadata.".into());
            return;
        };
        let item = match library::local_item(&path) {
            Ok(item) => item,
            Err(error) => {
                self.error = Some(error.into());
                return;
            }
        };
        self.close_overlays();
        self.metadata_path = Some(path);
        self.metadata_revision = 0;
        self.metadata_view.update(cx, |view, cx| {
            view.set_metadata(item.metadata, 0);
            view.set_candidates(Vec::new());
            cx.notify();
        });
        self.show_metadata = true;
        cx.notify();
    }

    fn selected_library_path(&self, cx: &Context<Self>) -> Option<PathBuf> {
        let view = self.library_view.read(cx);
        view.cursor()
            .and_then(|index| view.visible_rows().get(index))
            .and_then(|row| row.primary_path.clone())
    }

    fn drain_metadata_events(&mut self, cx: &mut Context<Self>) {
        let events = self.metadata_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                MetadataEditEvent::Save(plan) => {
                    if plan.revision != self.metadata_revision {
                        self.notice = Some("Metadata changed elsewhere; reopen the editor.".into());
                        continue;
                    }
                    let Some(path) = self.metadata_path.clone() else {
                        continue;
                    };
                    let kind = library::local_item(&path)
                        .map(|item| item.kind)
                        .unwrap_or(MediaKind::Movie);
                    let nfo = nfo_writer::from_plan(&plan.nfo, kind, &plan.metadata);
                    let result = nfo_path_for_media(&path)
                        .and_then(|sidecar| nfo_writer::write_nfo(&sidecar, &nfo, true));
                    match result {
                        Ok(()) => {
                            self.metadata_revision += 1;
                            self.metadata_view.update(cx, |view, cx| {
                                view.set_metadata(plan.metadata.clone(), self.metadata_revision);
                                cx.notify();
                            });
                            if let Ok(item) = library::local_item(&path) {
                                let watched =
                                    self.library_watched.get(&path).copied().unwrap_or(false);
                                self.library_view.update(cx, |view, _| {
                                    view.upsert_item(BrowserItem::new(item, watched, None), None);
                                });
                            }
                            self.notice = Some("Metadata saved to its NFO sidecar".into());
                        }
                        Err(error) => self.error = Some(error.into()),
                    }
                }
                MetadataEditEvent::SearchMatch(_) => {
                    self.notice = Some("Provider matching is not connected in this view.".into());
                }
                MetadataEditEvent::OpenArtwork(kind) => {
                    let Some(folder) = self
                        .metadata_path
                        .as_ref()
                        .and_then(|path| path.parent())
                        .map(PathBuf::from)
                    else {
                        self.error = Some("Artwork needs a media folder.".into());
                        continue;
                    };
                    let Some(picked) = crate::file_dialogs::open_file(
                        "Choose artwork",
                        &[("Images", &["jpg", "jpeg", "png", "webp"])],
                    ) else {
                        continue;
                    };
                    let ext = picked
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .map(|ext| ext.to_ascii_lowercase())
                        .filter(|ext| matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp"))
                        .unwrap_or_else(|| "jpg".to_owned());
                    let mut filename = format!("{}.{}", kind.as_str(), ext);
                    let mut destination = folder.join(&filename);
                    let mut suffix = 1;
                    while destination.exists() {
                        filename = format!("{}-{suffix}.{}", kind.as_str(), ext);
                        destination = folder.join(&filename);
                        suffix += 1;
                    }
                    if picked != destination {
                        if let Err(error) = std::fs::copy(&picked, &destination) {
                            self.error = Some(format!("Artwork copy failed: {error}").into());
                            continue;
                        }
                    }
                    self.metadata_view.update(cx, |view, cx| {
                        view.set_artwork_reference(kind, &filename);
                        cx.notify();
                    });
                }
                MetadataEditEvent::Close => self.show_metadata = false,
                MetadataEditEvent::Revert
                | MetadataEditEvent::Undo
                | MetadataEditEvent::Redo
                | MetadataEditEvent::SelectMatch(_)
                | MetadataEditEvent::ClearMatch => {}
            }
        }
    }

    // ---- media tools ---------------------------------------------------------

    fn open_media_tools(&mut self, cx: &mut Context<Self>) {
        self.close_overlays();
        self.feed_media_tools(cx);
        self.show_media_tools = true;
        cx.notify();
    }

    fn screenshot_root(&self) -> PathBuf {
        self.settings.screenshot_dir.clone().unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join("Pictures")
        })
    }

    fn feed_media_tools(&mut self, cx: &mut Context<Self>) {
        let info = self
            .playback
            .as_ref()
            .map(Playback::info)
            .cloned()
            .unwrap_or_default();
        let container = None;
        let source = self
            .playing_source
            .clone()
            .or_else(|| self.playlist.get(self.playlist_index).cloned());
        let details = MediaDetails {
            container,
            ..MediaDetails::default()
        };
        let (width, height) = self
            .video_size
            .map(|(width, height)| (width as u32, height as u32))
            .unwrap_or((info.width, info.height));
        let delay = 0.0;
        let root = self.screenshot_root();
        let screenshots =
            screenshot_gallery::scan(&root, ScanLimits::default()).unwrap_or_default();
        let width = width.max(2);
        let height = height.max(2);
        self.media_tools.update(cx, |view, cx| {
            view.set_media_info(&info, source.as_deref(), &details);
            view.set_adjustments(Some(VideoAdjustments::new(width, height)));
            view.set_subtitle_delay(delay);
            view.set_gallery_root(&root);
            view.set_screenshots(screenshots);
            cx.notify();
        });
    }

    fn drain_media_tools_events(&mut self, cx: &mut Context<Self>) {
        let events = self.media_tools.update(cx, |view, _| view.events());
        for event in events {
            match event {
                MediaToolsEvent::ApplyAdjustments(_) => {
                    self.notice =
                        Some("Video adjustments are not supported by native playback.".into());
                }
                MediaToolsEvent::ApplySubtitleStyle(_) => {
                    self.notice =
                        Some("Subtitle style is not supported by native playback.".into());
                }
                MediaToolsEvent::SetSubtitleDelay(_) => {
                    self.notice =
                        Some("Subtitle delay is not applied by the native engine.".into());
                }
                MediaToolsEvent::ApplyAudio(audio) => {
                    self.settings.audio_processing = audio;
                    if let Some(playback) = &mut self.playback {
                        playback.set_audio_dsp(self.settings.audio_dsp());
                    }
                }
                MediaToolsEvent::ScreenshotAction(plan) => match plan {
                    ScreenshotPlan::Open(plan) => {
                        if let Err(error) = open_external(&plan.path) {
                            self.error = Some(error.into());
                        }
                    }
                    ScreenshotPlan::Reveal(plan) => {
                        let parent = plan.path.parent().unwrap_or(Path::new("/"));
                        if let Err(error) = open_external(parent) {
                            self.notice = Some(error.into());
                        }
                    }
                    ScreenshotPlan::Delete(plan) => {
                        if let Err(error) = screenshot_gallery::execute_delete(&plan) {
                            self.error = Some(error.into());
                        }
                        self.feed_media_tools(cx);
                    }
                },
                MediaToolsEvent::CopyInfo(text) => {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                    self.notice = Some("Media information copied".into());
                }
                MediaToolsEvent::Close => self.show_media_tools = false,
            }
        }
    }

    fn screenshot(&mut self, cx: &mut Context<Self>) {
        self.notice = Some("Use Media tools to take a screenshot.".into());
        cx.notify();
    }

    // ---- SMB / UPnP browsers -------------------------------------------------

    fn open_smb_browser(&mut self, cx: &mut Context<Self>) {
        self.close_overlays();
        self.show_smb_browser = true;
        cx.notify();
    }

    fn drain_smb_browser_events(&mut self, cx: &mut Context<Self>) {
        let events = self.smb_browser_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                SmbBrowserEvent::Open(path) => {
                    self.start_queue(vec![path]);
                    self.show_smb_browser = false;
                }
                SmbBrowserEvent::Cancel => self.show_smb_browser = false,
                SmbBrowserEvent::SetRoot(root) => {
                    self.notice = Some(format!("SMB browsing not wired ({root}).").into());
                }
                SmbBrowserEvent::EnterDirectory(_)
                | SmbBrowserEvent::GoUp
                | SmbBrowserEvent::Back
                | SmbBrowserEvent::Forward
                | SmbBrowserEvent::Refresh => {}
            }
        }
    }

    fn open_upnp_browser(&mut self, cx: &mut Context<Self>) {
        self.close_overlays();
        self.show_upnp_browser = true;
        cx.notify();
    }

    fn drain_upnp_browser_events(&mut self, cx: &mut Context<Self>) {
        let events = self.upnp_browser_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                UpnpBrowserEvent::Play(url) => {
                    self.start_queue(vec![PathBuf::from(url)]);
                    self.show_upnp_browser = false;
                }
                UpnpBrowserEvent::Close => self.show_upnp_browser = false,
                UpnpBrowserEvent::SelectDevice(_)
                | UpnpBrowserEvent::FetchDescription { .. }
                | UpnpBrowserEvent::Browse { .. }
                | UpnpBrowserEvent::Enter { .. }
                | UpnpBrowserEvent::GoUp { .. }
                | UpnpBrowserEvent::Refresh { .. } => {
                    self.notice = Some("UPnP browsing not wired in this build.".into());
                }
            }
        }
    }

    // ---- track menu ----------------------------------------------------------

    fn open_track_menu(&mut self, cx: &mut Context<Self>) {
        if self.playback.is_none() {
            self.notice = Some("Open a file to choose tracks.".into());
            return;
        }
        self.close_overlays();
        self.feed_track_menu(cx);
        self.show_track_menu = true;
        cx.notify();
    }

    fn subtitle_target(&self) -> RenderTarget {
        let (width, height) = self.video_size.unwrap_or((1280.0, 720.0));
        RenderTarget {
            width: f64::from(width.max(1.0)),
            height: f64::from(height.max(1.0)),
        }
    }

    fn ass_frame_rect(&self, window: &Window) -> (f32, f32, f32, f32) {
        let bounds = window.bounds();
        let area_w = f32::from(bounds.size.width).max(1.0);
        let area_h = (f32::from(bounds.size.height) - 38.0 - 48.0).max(1.0);
        let video = self
            .video_size
            .map(|(width, height)| (width as u32, height as u32))
            .or_else(|| {
                self.playback
                    .as_ref()
                    .map(|playback| (playback.info().width, playback.info().height))
            })
            .filter(|(width, height)| *width > 0 && *height > 0);
        let (x, y, width, height) = match video {
            Some((video_w, video_h)) => {
                let scale = (area_w / video_w as f32).min(area_h / video_h as f32);
                let width = video_w as f32 * scale;
                let height = video_h as f32 * scale;
                (
                    (area_w - width) / 2.0,
                    (area_h - height) / 2.0,
                    width,
                    height,
                )
            }
            None => (0.0, 0.0, area_w, area_h),
        };
        (x, y + 38.0, width, height)
    }

    fn subtitle_candidates(&self) -> Vec<Candidate> {
        let source = self
            .playing_source
            .clone()
            .or_else(|| self.playlist.get(self.playlist_index).cloned());
        source
            .as_deref()
            .filter(|path| path.is_file())
            .map(|path| subtitle_service::plan(path, &self.settings))
            .unwrap_or_default()
    }

    fn current_subtitle_choice(&self) -> SubtitleChoice {
        if !matches!(self.subtitle_choice, SubtitleChoice::Off) {
            return self.subtitle_choice.clone();
        }
        if let Some(choice) = self.native_subtitles.selected() {
            return choice.clone();
        }
        if let Some(subs) = &self.subtitles {
            if let Some(candidate) = self
                .subtitle_candidates()
                .into_iter()
                .find(|candidate| candidate.path == subs.path)
            {
                return SubtitleChoice::External(candidate.id);
            }
        }
        self.playback
            .as_ref()
            .and_then(Playback::native)
            .and_then(|engine| match engine.selected_subtitle_track() {
                TrackSelection::Stream(index) => Some(SubtitleChoice::Embedded(index)),
                _ => None,
            })
            .unwrap_or(SubtitleChoice::Off)
    }

    fn feed_track_menu(&mut self, cx: &mut Context<Self>) {
        let media = self
            .playback
            .as_ref()
            .map(Playback::info)
            .cloned()
            .unwrap_or_default();
        let externals = self.subtitle_candidates();
        let missing: Vec<String> = externals
            .iter()
            .filter(|candidate| candidate.is_stale())
            .map(|candidate| candidate.id.clone())
            .collect();
        let native = self.playback.as_ref().and_then(Playback::native);
        let audio = native
            .map(|engine| engine.selected_audio_track())
            .unwrap_or(TrackSelection::Disabled);
        let subtitle = self.current_subtitle_choice();
        let chapter = native.and_then(|engine| engine.chapter_state().current);
        let delay = 0.0;
        self.track_menu.update(cx, |view, cx| {
            view.set_media(&media, externals);
            view.set_missing_externals(missing);
            view.set_current(audio, subtitle, chapter, delay);
            cx.notify();
        });
    }

    fn apply_subtitle_choice(&mut self, choice: SubtitleChoice, cx: &mut Context<Self>) {
        match choice.clone() {
            SubtitleChoice::Off => {
                if let Some(Playback::Native(engine)) = self.playback.as_mut() {
                    let _ = engine.select_subtitle_track(TrackSelection::Disabled);
                }
                let generation = self.native_subtitles.generation();
                let _ = self.native_subtitles.clear(generation);
                self.subtitles = None;
            }
            SubtitleChoice::Embedded(index) => {
                let generation = self.native_subtitles.generation();
                let style = self.settings.subtitle_style.clone();
                let position = self.settings.subtitle_position.clone();
                let target = self.subtitle_target();
                let mut asset = None;
                let mut failure = None;
                if let Some(Playback::Native(engine)) = self.playback.as_mut() {
                    match engine.select_subtitle_track(TrackSelection::Stream(index)) {
                        Ok(()) => asset = engine.subtitle_asset_path().map(Path::to_path_buf),
                        Err(error) => failure = Some(error.message.to_string()),
                    }
                }
                if let Some(message) = failure {
                    let _ = self.native_subtitles.clear(generation);
                    self.notice = Some(message.into());
                    return;
                }
                if let Err(error) = self.native_subtitles.select_track(
                    generation,
                    &choice,
                    asset.as_deref(),
                    &style,
                    &position,
                    target,
                ) {
                    let _ = self.native_subtitles.clear(generation);
                    self.notice = Some(error.to_string().into());
                    return;
                }
                self.subtitles = None;
            }
            SubtitleChoice::External(id) => {
                let Some(candidate) = self
                    .subtitle_candidates()
                    .into_iter()
                    .find(|candidate| candidate.id == id)
                else {
                    self.notice = Some("External subtitle is no longer available.".into());
                    return;
                };
                let generation = self.native_subtitles.generation();
                let style = self.settings.subtitle_style.clone();
                let position = self.settings.subtitle_position.clone();
                let target = self.subtitle_target();
                if let Err(error) = self.native_subtitles.select_track(
                    generation,
                    &choice,
                    Some(&candidate.path),
                    &style,
                    &position,
                    target,
                ) {
                    let _ = self.native_subtitles.clear(generation);
                    self.error = Some(error.to_string().into());
                    return;
                }
                self.subtitles = None;
            }
        }
        self.subtitle_choice = choice;
        self.feed_track_menu(cx);
        cx.notify();
    }

    fn cycle_subtitle(&mut self, step: isize, cx: &mut Context<Self>) {
        let choices: Vec<SubtitleChoice> = self
            .track_menu
            .read(cx)
            .rows()
            .into_iter()
            .filter(|row| row.enabled())
            .filter_map(|row| match row.kind {
                TrackRowKind::Subtitle(choice) => Some(choice),
                _ => None,
            })
            .collect();
        if choices.is_empty() {
            return;
        }
        let current = self.current_subtitle_choice();
        let position = choices
            .iter()
            .position(|choice| choice == &current)
            .unwrap_or(0);
        let next = (position as isize + step).rem_euclid(choices.len() as isize) as usize;
        self.apply_subtitle_choice(choices[next].clone(), cx);
    }

    fn drain_track_events(&mut self, cx: &mut Context<Self>) {
        let events = self.track_menu.update(cx, |view, _| view.events());
        for event in events {
            match event {
                TrackMenuEvent::SelectAudio { index } => {
                    if let Some(Playback::Native(engine)) = self.playback.as_mut() {
                        let selection = TrackSelection::Stream(index);
                        if let Err(error) = engine.select_audio_track(selection) {
                            self.error = Some(error.message.to_string().into());
                        }
                        self.feed_track_menu(cx);
                    }
                }
                TrackMenuEvent::SelectSubtitle { choice } => self.apply_subtitle_choice(choice, cx),
                TrackMenuEvent::ToggleSubtitle => {
                    if matches!(self.current_subtitle_choice(), SubtitleChoice::Off) {
                        self.cycle_subtitle(1, cx);
                    } else {
                        self.apply_subtitle_choice(SubtitleChoice::Off, cx);
                    }
                }
                TrackMenuEvent::NextSubtitle => self.cycle_subtitle(1, cx),
                TrackMenuEvent::PrevSubtitle => self.cycle_subtitle(-1, cx),
                TrackMenuEvent::SeekChapter { index } => {
                    let time = self
                        .playback
                        .as_ref()
                        .and_then(Playback::native)
                        .and_then(|engine| engine.chapters().get(index))
                        .map(|chapter| chapter.start);
                    match (time, self.playback.as_mut()) {
                        (Some(time), Some(playback)) => playback.seek(time),
                        _ => self.notice = Some("Chapter is no longer available.".into()),
                    }
                }
                TrackMenuEvent::CycleDelay { delta } => {
                    let _ = delta;
                    self.notice =
                        Some("Playback delay is not available in the native engine.".into());
                }
                TrackMenuEvent::OpenSubtitleSearch => self.open_subtitle_search(cx),
                TrackMenuEvent::Close => self.show_track_menu = false,
            }
        }
    }

    // ---- bookmarks -----------------------------------------------------------

    fn bookmark_key(&self) -> Option<crate::bookmarks::MediaKey> {
        self.playing_source
            .as_ref()
            .map(|path| crate::bookmarks::media_key(&crate::player::path_key(path)))
    }

    fn open_bookmarks(&mut self, cx: &mut Context<Self>) {
        self.close_overlays();
        self.refresh_bookmarks(cx);
        self.show_bookmarks = true;
        cx.notify();
    }

    fn refresh_bookmarks(&mut self, cx: &mut Context<Self>) {
        let media = self.bookmark_key();
        let position = self.playback.as_ref().map_or(0.0, Playback::position);
        let duration = self.playback.as_ref().map_or(0.0, Playback::duration);
        let chapters = self
            .playback
            .as_ref()
            .and_then(Playback::native)
            .map(|engine| {
                engine
                    .chapters()
                    .iter()
                    .map(|chapter| crate::bookmarks::Chapter {
                        title: chapter.title.clone().unwrap_or_default(),
                        start_seconds: chapter.start.max(0.0),
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let store = self.bookmark_store.clone();
        self.bookmarks_view.update(cx, |view, cx| {
            view.set_state(media.as_ref(), &store, position, duration, chapters);
            cx.notify();
        });
    }

    fn drain_bookmarks_events(&mut self, cx: &mut Context<Self>) {
        let events = self.bookmarks_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                BookmarksEvent::Seek(position) => {
                    if let Some(playback) = &mut self.playback {
                        playback.seek(position.max(0.0));
                        self.notice = None;
                    }
                }
                BookmarksEvent::Add { label } => {
                    let Some(key) = self.bookmark_key() else {
                        continue;
                    };
                    let position = self.playback.as_ref().map_or(0.0, Playback::position);
                    let duration = self.playback.as_ref().map_or(0.0, Playback::duration);
                    let input = crate::bookmarks::AddBookmark {
                        position_seconds: position,
                        duration_seconds: Some(duration).filter(|duration| *duration > 0.0),
                        label: Some(label).filter(|label| !label.trim().is_empty()),
                        created_at: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|elapsed| elapsed.as_secs() as i64)
                            .unwrap_or(0),
                        chapter: None,
                    };
                    match self.bookmark_store.add(&key, input) {
                        Ok(_) => self.refresh_bookmarks(cx),
                        Err(error) => self.error = Some(error.to_string().into()),
                    }
                }
                BookmarksEvent::Rename { id, label } => {
                    let Some(key) = self.bookmark_key() else {
                        continue;
                    };
                    match self.bookmark_store.rename(&key, id, &label) {
                        Ok(()) => self.refresh_bookmarks(cx),
                        Err(error) => self.error = Some(error.to_string().into()),
                    }
                }
                BookmarksEvent::Delete(id) => {
                    let Some(key) = self.bookmark_key() else {
                        continue;
                    };
                    match self.bookmark_store.delete(&key, id) {
                        Ok(_) => self.refresh_bookmarks(cx),
                        Err(error) => self.error = Some(error.to_string().into()),
                    }
                }
                BookmarksEvent::Export => match self.bookmark_store.to_json() {
                    Ok(json) => {
                        if let Some(path) = crate::file_dialogs::save_file(
                            "Export bookmarks",
                            "bookmarks.json",
                            &[("JSON", &["json"])],
                        ) {
                            if let Err(error) = std::fs::write(&path, json) {
                                self.error = Some(format!("Export failed: {error}").into());
                            } else {
                                self.notice = Some("Bookmarks exported".into());
                            }
                        }
                    }
                    Err(error) => self.error = Some(error.to_string().into()),
                },
                BookmarksEvent::Import => {
                    if let Some(path) =
                        crate::file_dialogs::open_file("Import bookmarks", &[("JSON", &["json"])])
                    {
                        match std::fs::read_to_string(&path) {
                            Ok(text) => match self.bookmark_store.merge_json(&text) {
                                Ok(_) => {
                                    self.refresh_bookmarks(cx);
                                    self.notice = Some("Bookmarks imported".into());
                                }
                                Err(error) => self.error = Some(error.to_string().into()),
                            },
                            Err(error) => {
                                self.error = Some(format!("Import failed: {error}").into())
                            }
                        }
                    }
                }
                BookmarksEvent::Close => self.show_bookmarks = false,
            }
        }
        cx.notify();
    }

    // ---- subtitle sync/search ------------------------------------------------

    fn open_subtitle_sync(&mut self, cx: &mut Context<Self>) {
        let Some(subs) = &self.subtitles else {
            self.notice = Some("Load an external subtitle before syncing it.".into());
            return;
        };
        let cues = subs.cues.clone();
        self.close_overlays();
        let position = self.playback.as_ref().map_or(0.0, Playback::position);
        self.subtitle_sync_view.update(cx, |view, cx| {
            let _ = view.set_cues(&cues);
            view.set_current_time(position);
            cx.notify();
        });
        self.show_subtitle_sync = true;
        cx.notify();
    }

    fn drain_subtitle_sync_events(&mut self, cx: &mut Context<Self>) {
        let events = self.subtitle_sync_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                SubtitleSyncEvent::Apply => {
                    let cues = self.subtitle_sync_view.read(cx).cues().to_vec();
                    let Some(path) = self.subtitles.as_ref().map(|subs| subs.path.clone()) else {
                        self.notice = Some("No external subtitle is loaded.".into());
                        continue;
                    };
                    if let Ok(editor) = crate::subtitle_sync::SubtitleSync::new(&cues) {
                        match crate::subs::from_text(&path, &editor.export_srt()) {
                            Ok(subtitles) => {
                                self.subtitles = Some(subtitles);
                                self.notice = Some("Subtitle timing applied".into());
                            }
                            Err(error) => self.error = Some(error.into()),
                        }
                    }
                }
                SubtitleSyncEvent::Export(format) => {
                    let cues = self.subtitle_sync_view.read(cx).cues().to_vec();
                    let ext = match format {
                        crate::subtitle_search::SubtitleFormat::Srt => "srt",
                        crate::subtitle_search::SubtitleFormat::Ass => "ass",
                        crate::subtitle_search::SubtitleFormat::Vtt => "vtt",
                    };
                    if let Some(path) = crate::file_dialogs::save_file(
                        "Export subtitles",
                        &format!("subtitles.{ext}"),
                        &[("Subtitles", &[ext])],
                    ) {
                        if let Ok(editor) = crate::subtitle_sync::SubtitleSync::new(&cues) {
                            let text = match format {
                                crate::subtitle_search::SubtitleFormat::Srt => editor.export_srt(),
                                crate::subtitle_search::SubtitleFormat::Ass => editor.export_ass(),
                                crate::subtitle_search::SubtitleFormat::Vtt => editor.export_vtt(),
                            };
                            if let Err(error) = std::fs::write(&path, text) {
                                self.error = Some(format!("Export failed: {error}").into());
                            } else {
                                self.notice = Some("Subtitles exported".into());
                            }
                        }
                    }
                }
                SubtitleSyncEvent::Close => self.show_subtitle_sync = false,
                _ => {}
            }
        }
    }

    fn open_subtitle_search(&mut self, cx: &mut Context<Self>) {
        self.close_overlays();
        if let Some(path) = self.playing_source.clone() {
            self.subtitle_search_view.update(cx, |view, cx| {
                view.set_media_path(&path);
                cx.notify();
            });
        }
        self.show_subtitle_search = true;
        cx.notify();
    }

    fn drain_subtitle_search_events(&mut self, cx: &mut Context<Self>) {
        let events = self
            .subtitle_search_view
            .update(cx, |view, _| view.events());
        for event in events {
            match event {
                SubtitleSearchEvent::Close => self.show_subtitle_search = false,
                SubtitleSearchEvent::Download(id) => {
                    self.notice = Some(format!("Subtitle selected: {id}").into());
                }
                SubtitleSearchEvent::Search(_) => {
                    self.subtitle_search_view.update(cx, |view, cx| {
                        view.set_loading(false);
                        view.set_error(Some(
                            "Subtitle search service is not wired in this build.".to_string(),
                        ));
                        cx.notify();
                    });
                }
                SubtitleSearchEvent::SelectLocal(path) => match crate::subs::load(&path) {
                    Ok(subtitles) => {
                        self.subtitles = Some(subtitles);
                        self.subtitle_choice = SubtitleChoice::Off;
                        if let Some(native) = self.playback.as_mut().and_then(Playback::native_mut)
                        {
                            let _ = native.select_subtitle_track(TrackSelection::Disabled);
                        }
                        self.show_subtitle_search = false;
                        self.notice = Some("Local subtitle loaded".into());
                    }
                    Err(error) => self.error = Some(error.into()),
                },
            }
        }
    }

    // ---- playlist save/load --------------------------------------------------

    fn playlist_save_entries(&self) -> Vec<M3uEntry> {
        self.playlist
            .iter()
            .map(|path| M3uEntry {
                location: path.clone(),
                title: path
                    .file_stem()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                duration: -1.0,
            })
            .collect()
    }

    fn open_playlist_save_dialog(&mut self, cx: &mut Context<Self>) {
        self.close_overlays();
        let count = self.playlist.len();
        self.playlist_save_view.update(cx, |view, cx| {
            view.set_mode(PlaylistDialogMode::Save);
            view.set_entry_count(count);
            view.set_overwrite_warning(false);
            view.set_import_summary(ImportSummary {
                entries: 0,
                duplicates: 0,
            });
            cx.notify();
        });
        self.show_playlist_save = true;
        cx.notify();
    }

    fn open_playlist_load_dialog(&mut self, cx: &mut Context<Self>) {
        self.close_overlays();
        self.playlist_save_view.update(cx, |view, cx| {
            view.set_mode(PlaylistDialogMode::Load);
            view.set_overwrite_warning(false);
            cx.notify();
        });
        self.show_playlist_save = true;
        cx.notify();
    }

    fn drain_playlist_save_events(&mut self, cx: &mut Context<Self>) {
        let events = self.playlist_save_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                PlaylistSaveEvent::Save {
                    path,
                    format,
                    relative: _,
                } => {
                    let entries = self.playlist_save_entries();
                    let result = match format {
                        PlaylistFormat::Pls => {
                            let pls_entries: Vec<crate::playlist_pls::PlsEntry> = entries
                                .iter()
                                .map(|entry| crate::playlist_pls::PlsEntry {
                                    location: entry.location.clone(),
                                    title: entry.title.clone(),
                                    duration: if entry.duration > 0.0 {
                                        entry.duration as i64
                                    } else {
                                        -1
                                    },
                                })
                                .collect();
                            crate::playlist_pls::export_pls(&path, &pls_entries)
                        }
                        PlaylistFormat::M3u8 => playlist_io::export_m3u8(&path, &entries),
                    };
                    match result {
                        Ok(()) => {
                            self.notice =
                                Some(format!("Saved playlist to {}", path.display()).into());
                            self.show_playlist_save = false;
                        }
                        Err(error) => self.error = Some(error.into()),
                    }
                }
                PlaylistSaveEvent::Load { path } => {
                    let loaded = if crate::playlist_pls::is_pls(&path) {
                        crate::playlist_pls::import_pls(&path)
                    } else {
                        playlist_io::import_m3u(&path)
                    };
                    match loaded {
                        Ok(paths) => {
                            let count = paths.len();
                            let mut duplicates = 0usize;
                            for path in paths {
                                if self.playlist.contains(&path) {
                                    duplicates += 1;
                                    continue;
                                }
                                self.playlist.push(path);
                            }
                            self.feed_queue(cx);
                            self.playlist_save_view.update(cx, |view, cx| {
                                view.set_import_summary(ImportSummary {
                                    entries: count,
                                    duplicates,
                                });
                                cx.notify();
                            });
                            self.notice = Some(format!("Loaded {count} entries").into());
                            self.show_playlist_save = false;
                        }
                        Err(error) => self.error = Some(error.into()),
                    }
                }
                PlaylistSaveEvent::Browse => {
                    let mode = self.playlist_save_view.read(cx).mode();
                    let picked = match mode {
                        PlaylistDialogMode::Save => crate::file_dialogs::save_file(
                            "Save playlist",
                            "playlist.m3u8",
                            &[("Playlists", &["m3u8", "m3u", "pls"])],
                        ),
                        PlaylistDialogMode::Load => crate::file_dialogs::open_file(
                            "Open playlist",
                            &[("Playlists", &["m3u8", "m3u", "pls"])],
                        ),
                    };
                    if let Some(path) = picked {
                        self.playlist_save_view.update(cx, |view, cx| {
                            view.set_path(&path);
                            if let Some(format) = crate::ui_playlist_save::detect_format(&path) {
                                view.set_format(format);
                            }
                            cx.notify();
                        });
                    }
                }
                PlaylistSaveEvent::ConfirmOverwrite => {}
                PlaylistSaveEvent::Cancel => self.show_playlist_save = false,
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

    fn power_host_state(&self) -> crate::app_power_features::PowerHostState {
        let (position, duration, backend) = match self.playback.as_ref() {
            Some(pb) => (pb.position(), pb.duration(), pb.backend()),
            None => (0.0, 0.0, "idle"),
        };
        crate::app_power_features::PowerHostState {
            paused: self.paused,
            volume: self.settings.volume,
            muted: self.settings.muted,
            speed: self.settings.speed,
            position,
            duration,
            backend,
            video_size: self.video_size.map(|(w, h)| (w as u32, h as u32)),
            media_label: self
                .playing_source
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned()),
        }
    }

    fn poll_power_features(&mut self, cx: &mut Context<Self>) {
        if let (Some(source), Some(Playback::Native(engine))) =
            (self.playing_source.as_ref(), self.playback.as_ref())
        {
            let key = source.to_string_lossy();
            self.power
                .sync_auto_profiles_for_engine(&key, engine, false);
        }
        let host = self.power_host_state();
        let effects = self
            .power
            .drain_ipc(&host, self.playback.as_mut().and_then(Playback::native_mut));
        let mut changed = false;
        for effect in effects {
            changed = true;
            self.apply_power_effect(effect, cx);
        }
        if changed {
            cx.notify();
        }
    }

    fn apply_power_effect(
        &mut self,
        effect: crate::app_power_features::PowerActionEffect,
        cx: &mut Context<Self>,
    ) {
        use crate::app_power_features::PowerActionEffect;
        match effect {
            PowerActionEffect::SetPaused(paused) => {
                self.paused = paused;
                if let Some(pb) = self.playback.as_mut() {
                    pb.set_paused(paused);
                }
            }
            PowerActionEffect::TogglePause => self.toggle_play(cx),
            PowerActionEffect::SeekAbsolute(pos) => {
                if let Some(pb) = self.playback.as_mut() {
                    pb.seek(pos.max(0.0));
                }
            }
            PowerActionEffect::SeekRelative(delta) => self.seek_by(delta, cx),
            PowerActionEffect::SetVolume(vol) => {
                self.settings.volume = vol.clamp(0.0, 2.0);
                if let Some(pb) = self.playback.as_mut() {
                    pb.set_volume(self.settings.volume);
                }
            }
            PowerActionEffect::SetMuted(muted) => {
                self.settings.muted = muted;
                if let Some(pb) = self.playback.as_mut() {
                    pb.set_muted(muted);
                }
            }
            PowerActionEffect::SetSpeed(speed) => self.set_speed_value(speed),
            PowerActionEffect::StepFrameForward => {
                self.paused = true;
            }
            PowerActionEffect::ToggleAbLoop => self.toggle_ab_loop(cx),
            PowerActionEffect::ClearAbLoop => {
                self.notice = Some("A-B loop cleared".into());
            }
            PowerActionEffect::AudioDelayChanged(ms) => {
                self.notice = Some(format!("Audio delay: {ms:+.0} ms").into());
            }
            PowerActionEffect::EqPresetChanged(preset) => {
                self.notice = Some(format!("Audio EQ preset: {}", preset.name()).into());
            }
            PowerActionEffect::KeymapPresetChanged(preset) => {
                self.notice = Some(format!("Keymap preset: {}", preset.name()).into());
            }
            PowerActionEffect::StatsHudToggled(_) => {}
            PowerActionEffect::Notice(text) => {
                self.notice = Some(text.into());
            }
            PowerActionEffect::Quit => {
                self.remember_current();
                cx.quit();
            }
        }
    }

    fn step_frame_forward(&mut self, cx: &mut Context<Self>) {
        if let Some(Playback::Native(engine)) = self.playback.as_mut() {
            match engine.step_frame_forward() {
                Ok(()) => {
                    self.paused = true;
                    self.notice = Some("Stepped +1 frame".into());
                }
                Err(error) => {
                    self.notice = Some(error.message.to_string().into());
                }
            }
        } else {
            self.notice = Some("No active playback for frame step.".into());
        }
        cx.notify();
    }

    fn toggle_ab_loop(&mut self, cx: &mut Context<Self>) {
        let pos = self
            .playback
            .as_ref()
            .map(Playback::position)
            .unwrap_or(0.0);
        let msg = self
            .power
            .step_ab_loop(pos, self.playback.as_mut().and_then(Playback::native_mut));
        self.notice = Some(msg.into());
        cx.notify();
    }

    fn dispatch_power_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        use nova_engine::keymap::{KeymapPreset, PlayerAction};
        let key = event.keystroke.key.as_str();
        let ctrl = event.keystroke.modifiers.control;
        let alt = event.keystroke.modifiers.alt;
        let shift = event.keystroke.modifiers.shift;

        if shift && !ctrl && !alt && key.eq_ignore_ascii_case("i") {
            self.power.toggle_stats_hud();
            return true;
        }
        if ctrl && shift && !alt && key.eq_ignore_ascii_case("k") {
            let preset = self.power.cycle_keymap_preset();
            self.notice = Some(format!("Keymap preset: {}", preset.name()).into());
            return true;
        }
        if shift && !ctrl && !alt && key.eq_ignore_ascii_case("e") {
            let preset = self
                .power
                .cycle_eq_preset(self.playback.as_ref().and_then(Playback::native));
            self.notice = Some(format!("Audio EQ preset: {}", preset.name()).into());
            return true;
        }
        if shift && !ctrl && !alt && key == "[" {
            let ms = self
                .power
                .adjust_audio_delay(-50.0, self.playback.as_ref().and_then(Playback::native));
            self.notice = Some(format!("Audio delay: {ms:+.0} ms").into());
            return true;
        }
        if shift && !ctrl && !alt && key == "]" {
            let ms = self
                .power
                .adjust_audio_delay(50.0, self.playback.as_ref().and_then(Playback::native));
            self.notice = Some(format!("Audio delay: {ms:+.0} ms").into());
            return true;
        }
        if self.power.keymap_preset() == KeymapPreset::Nova {
            return false;
        }
        let Some(action) = self.power.resolve_key(key, ctrl, alt, shift) else {
            return false;
        };
        match action {
            PlayerAction::PlayPause => self.toggle_play(cx),
            PlayerAction::SeekShortBack => self.seek_by(-5.0, cx),
            PlayerAction::SeekShortForward => self.seek_by(5.0, cx),
            PlayerAction::SeekMediumBack => self.seek_by(-15.0, cx),
            PlayerAction::SeekMediumForward => self.seek_by(15.0, cx),
            PlayerAction::SeekLongBack => self.seek_by(-60.0, cx),
            PlayerAction::SeekLongForward => self.seek_by(60.0, cx),
            PlayerAction::FrameStepForward => self.step_frame_forward(cx),
            PlayerAction::AbLoopSet => self.toggle_ab_loop(cx),
            PlayerAction::AbLoopClear => {
                self.power
                    .clear_ab_loop(self.playback.as_mut().and_then(Playback::native_mut));
                self.notice = Some("A-B loop cleared".into());
            }
            PlayerAction::VolumeUp => self.set_volume(0.05, cx),
            PlayerAction::VolumeDown => self.set_volume(-0.05, cx),
            PlayerAction::MuteToggle => self.toggle_mute(cx),
            PlayerAction::AudioDelayIncrease => {
                let ms = self
                    .power
                    .adjust_audio_delay(50.0, self.playback.as_ref().and_then(Playback::native));
                self.notice = Some(format!("Audio delay: {ms:+.0} ms").into());
            }
            PlayerAction::AudioDelayDecrease => {
                let ms = self
                    .power
                    .adjust_audio_delay(-50.0, self.playback.as_ref().and_then(Playback::native));
                self.notice = Some(format!("Audio delay: {ms:+.0} ms").into());
            }
            PlayerAction::AudioDelayReset => {
                self.power
                    .reset_audio_delay(self.playback.as_ref().and_then(Playback::native));
                self.notice = Some("Audio delay reset to 0 ms".into());
            }
            PlayerAction::ToggleStatsHud => {
                self.power.toggle_stats_hud();
            }
            PlayerAction::ToggleFullscreen => window.toggle_fullscreen(),
            PlayerAction::TogglePip => self.toggle_pip(window, cx),
            PlayerAction::PlaylistNext => self.next_media(cx),
            PlayerAction::PlaylistPrev => self.prev_media(cx),
            PlayerAction::OpenFile => self.open_file(cx),
            PlayerAction::Quit => self.quit(window, cx),
            _ => return false,
        }
        true
    }

    fn stats_hud_overlay(&self) -> impl IntoElement {
        let host = self.power_host_state();
        let lines = self
            .power
            .format_telemetry_hud(&host, self.playback.as_ref().and_then(Playback::native));
        div()
            .absolute()
            .top(px(44.0))
            .left(px(14.0))
            .px(px(12.0))
            .py(px(8.0))
            .rounded_md()
            .bg(rgba(0x0b0f17dd))
            .border_1()
            .border_color(rgb(BORDER))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .children(
                lines
                    .into_iter()
                    .map(|line| div().text_size(px(11.5)).text_color(rgb(TEXT)).child(line)),
            )
    }

    fn quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.remember_current();
        self.save_window(window);
        cx.quit();
    }

    fn handle_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        if self.show_first_run {
            let _ = self
                .first_run_view
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_first_run_events(cx);
            return;
        }
        if self.resume_prompt.is_some() {
            if key.eq_ignore_ascii_case("enter") || key.eq_ignore_ascii_case("r") {
                self.resume_from_saved(cx);
            } else if key.eq_ignore_ascii_case("escape") || key.eq_ignore_ascii_case("s") {
                self.start_over(cx);
            }
            return;
        }
        if self.palette.read(cx).is_open() {
            let _ = self
                .palette
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_palette_events(window, cx);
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
        if self.show_settings {
            let _ = self
                .settings_view
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_settings_events(cx);
            return;
        }
        if self.show_library {
            let _ = self
                .library_view
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_library_view_events(cx);
            return;
        }
        if self.show_metadata {
            let _ = self
                .metadata_view
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_metadata_events(cx);
            return;
        }
        if self.show_media_tools {
            let _ = self
                .media_tools
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_media_tools_events(cx);
            return;
        }
        if self.show_smb_browser {
            let _ = self
                .smb_browser_view
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_smb_browser_events(cx);
            return;
        }
        if self.show_upnp_browser {
            let _ = self
                .upnp_browser_view
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_upnp_browser_events(cx);
            return;
        }
        if self.show_track_menu {
            let _ = self
                .track_menu
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_track_events(cx);
            return;
        }
        if self.show_playlist_save {
            let _ = self
                .playlist_save_view
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_playlist_save_events(cx);
            return;
        }
        if self.show_bookmarks {
            let _ = self
                .bookmarks_view
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_bookmarks_events(cx);
            return;
        }
        if self.show_subtitle_sync {
            let _ = self
                .subtitle_sync_view
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_subtitle_sync_events(cx);
            return;
        }
        if self.show_subtitle_search {
            let _ = self
                .subtitle_search_view
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_subtitle_search_events(cx);
            return;
        }
        if self.show_collections {
            let _ = self
                .collections_view
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_collections_events(cx);
            return;
        }
        if self.show_smart_rules {
            let _ = self
                .smart_rules_view
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_smart_rule_events(cx);
            return;
        }
        if self.show_continue {
            let _ = self
                .continue_watching
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_continue_events(cx);
            return;
        }
        if self.show_about {
            let _ = self
                .about
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_about_events(cx);
            return;
        }
        if self.show_providers {
            let _ = self
                .provider_view
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_provider_events(cx);
            return;
        }
        if event.keystroke.modifiers.control
            && !event.keystroke.modifiers.shift
            && key.eq_ignore_ascii_case("k")
        {
            self.open_provider_config(cx);
            return;
        }
        if event.keystroke.modifiers.control
            && event.keystroke.modifiers.shift
            && key.eq_ignore_ascii_case("p")
        {
            self.open_palette(cx);
            return;
        }
        if event.keystroke.modifiers.control && key.eq_ignore_ascii_case("s") {
            self.open_playlist_save_dialog(cx);
            return;
        }
        if event.keystroke.modifiers.control && key.eq_ignore_ascii_case("o") {
            self.open_playlist_load_dialog(cx);
            return;
        }
        if self.dispatch_power_key(event, window, cx) {
            cx.notify();
            return;
        }
        if key.eq_ignore_ascii_case("p") && event.keystroke.modifiers.alt {
            self.toggle_pip(window, cx);
            return;
        }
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
            "f" | "f11" => window.toggle_fullscreen(),
            "o" => self.open_file(cx),
            "t" => self.open_source_dialog(cx),
            "l" => self.toggle_queue(cx),
            "i" => self.open_library(cx),
            "a" => self.open_track_menu(cx),
            "j" if !event.keystroke.modifiers.control && !event.keystroke.modifiers.alt => {
                self.open_bookmarks(cx)
            }
            "y" if !event.keystroke.modifiers.control && !event.keystroke.modifiers.alt => {
                self.open_subtitle_sync(cx)
            }
            "c" if !event.keystroke.modifiers.control && !event.keystroke.modifiers.alt => {
                self.open_subtitle_search(cx)
            }
            "r" if event.keystroke.modifiers.shift => self.open_smart_rules(cx),
            "r" if !event.keystroke.modifiers.control && !event.keystroke.modifiers.alt => {
                self.open_collections(cx)
            }
            "h" if !event.keystroke.modifiers.control && !event.keystroke.modifiers.alt => {
                self.open_continue_watching(cx)
            }
            "f1" => self.open_about(cx),
            "s" => self.open_settings(cx),
            "e" => self.open_media_tools(cx),
            "d" => self.open_metadata_editor(None, cx),
            "g" => self.open_smb_browser(cx),
            "u" => self.open_upnp_browser(cx),
            "v" => self.screenshot(cx),
            "." => self.step_frame_forward(cx),
            "escape" => {
                self.close_overlays();
                self.power.set_stats_hud(false);
                self.magnet_session.cancel();
                self.magnet_fetch = None;
                self.torrent_status = None;
                self.notice = None;
                self.error = None;
            }
            "q" => self.quit(window, cx),
            "?" => self.notice = Some(HELP_TEXT.into()),
            _ => {}
        }
        cx.notify();
    }

    fn poll_playback(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Read the counter before draining: a frame that lands during the
        // drain bumps it again and wakes the pump on the next compositor tick.
        let sent = self.playback.as_ref().map_or(0, Playback::frames_sent);
        let counter = self.playback.as_ref().and_then(Playback::frame_counter);
        let has_video = self.playback.as_ref().is_some_and(Playback::has_video)
            && !self.settings.video_disabled();
        if let Some(frame) = self.playback.as_ref().and_then(Playback::try_recv_frame) {
            let size = (frame.width as f32, frame.height as f32);
            if let Some(image) = frame_to_image(&frame) {
                if let Some(old) = self.image.replace(image) {
                    // A new RenderImage gets a new id; without removing the old
                    // one, GPUI keeps its texture in the atlas forever.
                    cx.drop_image(old, Some(window));
                }
            }
            self.video_size = Some(size);
            self.sync_pip_video(cx);
            if let Some(playback) = &self.playback {
                playback.recycle_frame(frame);
            }
        }
        if self.playback.is_some() && !self.paused {
            if let Some(counter) = counter.filter(|_| has_video) {
                self.frame_pump.observe(sent);
                self.frame_pump.ensure_armed(window, counter);
            } else {
                // No frame counter to follow (audio-only): keep the
                // transport clock and HUD moving every compositor tick.
                self.frame_pump.detach();
                window.request_animation_frame();
            }
        } else {
            self.frame_pump.detach();
        }
        self.poll_power_features(cx);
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
                    .text_color(rgb(TEXT_DIM))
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
            .bg(rgb(SURFACE_ALT))
            .border_1()
            .border_color(rgb(BORDER))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(11.5))
            .text_color(rgb(TEXT))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(BORDER)))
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
                    .child(div().text_size(px(11.5)).text_color(rgb(TEXT_DIM)).child(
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

    fn top_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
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
                        .text_color(rgb(ACCENT_TEXT))
                        .child(self.torrent_status.clone().unwrap_or_default()),
                )
            })
            .child(self.button("library", "Library", cx, |this, cx| this.open_library(cx)))
            .child(self.button("tools", "Tools", cx, |this, cx| this.open_media_tools(cx)))
            .child(self.button("network", "Network", cx, |this, cx| {
                this.open_smb_browser(cx)
            }))
            .child(self.button("settings", "Settings", cx, |this, cx| {
                this.open_settings(cx)
            }))
            .child(self.button("bookmarks", "Marks", cx, |this, cx| this.open_bookmarks(cx)))
            .child(self.button("subs", "Subs", cx, |this, cx| this.open_subtitle_search(cx)))
            .child(self.button("sync", "Sync", cx, |this, cx| this.open_subtitle_sync(cx)))
            .child(self.button("collections", "Lists", cx, |this, cx| {
                this.open_collections(cx)
            }))
            .child(self.button("smart-rules", "Rules", cx, |this, cx| {
                this.open_smart_rules(cx)
            }))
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
                    .text_color(rgb(TEXT_DIM))
                    .child(format_time(position)),
            )
            .child(
                div()
                    .flex_1()
                    .h(px(6.0))
                    .rounded_full()
                    .bg(rgb(SURFACE_HOVER))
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
                    .text_color(rgb(TEXT_DIM))
                    .child(format_time(duration)),
            )
            .child(self.button("tracks", "Tracks", cx, |this, cx| this.open_track_menu(cx)))
            .child(
                div()
                    .id("pip")
                    .h(px(28.0))
                    .px(px(10.0))
                    .rounded_md()
                    .bg(rgb(SURFACE_ALT))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.5))
                    .text_color(rgb(TEXT))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(BORDER)))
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

/// Fetch, verify, stage and, when possible, swap the portable tarball.
fn stage_update(plan: crate::update_check::UpdatePlan) -> LinuxUpdateResult {
    use crate::update_install::{DownloadTransport, FetchRequest};

    let transport = crate::update_transport::UreqFetchTransport::new();
    let fetch = |url: &str, expected_len: u64| {
        transport
            .fetch(&FetchRequest {
                url: url.to_owned(),
                resume_from: 0,
                expected_len,
            })
            .map(|response| response.body)
    };
    let staged = (|| {
        let checksums_url = plan.checksums_url.clone().ok_or("no checksums")?;
        let checksums = fetch(&checksums_url, 256 * 1024)?;
        let update = crate::linux_update::plan(&plan, &String::from_utf8_lossy(&checksums))
            .map_err(|error| error.to_string())?;
        let bytes = fetch(&update.url, update.size)?;
        let root = crate::app_dirs::data_dir()
            .join("nova-player")
            .join("updates");
        let staged = crate::linux_update::stage(&update, &bytes, &root)
            .map_err(|error| error.to_string())?;
        let current = std::env::current_exe().map_err(|error| error.to_string())?;
        let swapped =
            crate::linux_update::swap(&current, &staged).map_err(|error| error.to_string())?;
        Ok::<_, String>((update.version, staged, swapped))
    })();
    match staged {
        Ok((version, staged, swapped)) => LinuxUpdateResult::Staged {
            plan: Box::new(plan),
            version,
            staged,
            swapped,
        },
        Err(error) => LinuxUpdateResult::Error(error),
    }
}

impl Render for LinuxPlayer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(old) = self.retired_image.take() {
            cx.drop_image(old, Some(window));
        }
        if let Some(notice) = self.playback.as_ref().and_then(Playback::take_notice) {
            self.notice = Some(notice.into());
        }
        if !self.focused_once {
            window.focus(&self.focus);
            self.focused_once = true;
        }
        self.poll_torrent(window);
        if self.update_rx.is_some() {
            // Keep polling until the background check reports back.
            window.request_animation_frame();
        }
        if self.show_magnet {
            self.sync_magnet_view(cx);
        }
        self.drain_open_dialog_events(cx);
        self.drain_magnet_events(cx);
        self.drain_playlist_events(cx);
        self.poll_library(cx);
        self.poll_update(cx);
        self.drain_settings_events(cx);
        self.drain_library_view_events(cx);
        self.drain_metadata_events(cx);
        self.drain_media_tools_events(cx);
        self.drain_smb_browser_events(cx);
        self.drain_upnp_browser_events(cx);
        self.drain_track_events(cx);
        self.drain_playlist_save_events(cx);
        self.drain_bookmarks_events(cx);
        self.drain_subtitle_sync_events(cx);
        self.drain_subtitle_search_events(cx);
        self.drain_collections_events(cx);
        self.drain_smart_rule_events(cx);
        self.drain_continue_events(cx);
        self.drain_palette_events(window, cx);
        self.drain_about_events(cx);
        self.drain_first_run_events(cx);
        self.drain_provider_events(cx);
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
        let (ass_x, ass_y, ass_w, ass_h) = self.ass_frame_rect(window);
        let ass_time = self.playback.as_ref().map_or(0.0, Playback::position);
        let native_frame = if self.settings.subtitles && self.native_subtitles.is_loaded() {
            let target = RenderTarget {
                width: f64::from(ass_w.max(1.0)),
                height: f64::from(ass_h.max(1.0)),
            };
            let generation = self.native_subtitles.generation();
            Some(self.native_subtitles.frame(generation, ass_time, target))
        } else {
            None
        };
        let ass_rect = AssFrame {
            x: ass_x,
            y: ass_y,
            width: ass_w,
            height: ass_h,
            time: ass_time,
        };
        let ass = self.ass_overlay.clone();
        match native_frame {
            Some(frame) => ass.update(cx, |view, cx| view.set_plan(Some(frame.plan), ass_rect, cx)),
            None => ass.update(cx, |view, cx| view.set_plan(None, ass_rect, cx)),
        }
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .font_family(FONT)
            .text_size(px(13.0))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::handle_key))
            .child(self.top_bar(cx))
            .child(
                div()
                    .flex_1()
                    .relative()
                    .overflow_hidden()
                    .child(self.video_element()),
            )
            // ASS text sits above the video but below every panel.
            .child(self.ass_overlay.clone())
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
            .when(self.power.show_stats_hud(), |this| {
                this.child(self.stats_hud_overlay())
            })
            .when_some(self.error.clone(), |this, error| {
                this.child(
                    div()
                        .absolute()
                        .left(px(16.0))
                        .right(px(16.0))
                        .top(px(48.0))
                        .p(px(10.0))
                        .bg(rgb(SURFACE_ALT))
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
                        .bg(rgb(SURFACE_ALT))
                        .border_1()
                        .border_color(rgb(BORDER))
                        .rounded_md()
                        .text_size(px(11.0))
                        .text_color(rgb(TEXT_DIM))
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
            .when(self.show_settings, |this| {
                this.child(centered_modal(self.settings_view.clone(), 760.0, 0.86))
            })
            .when(self.show_library, |this| {
                this.child(centered_modal(self.library_view.clone(), 960.0, 0.86))
            })
            .when(self.show_metadata, |this| {
                this.child(centered_modal(self.metadata_view.clone(), 900.0, 0.88))
            })
            .when(self.show_media_tools, |this| {
                this.child(centered_modal(self.media_tools.clone(), 900.0, 0.86))
            })
            .when(self.show_smb_browser, |this| {
                this.child(centered_modal(self.smb_browser_view.clone(), 860.0, 0.84))
            })
            .when(self.show_upnp_browser, |this| {
                this.child(centered_modal(self.upnp_browser_view.clone(), 860.0, 0.84))
            })
            .when(self.show_track_menu, |this| {
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .bg(rgba(0x00000066))
                        .flex()
                        .items_center()
                        .justify_center()
                        .occlude()
                        .child(self.track_menu.clone()),
                )
            })
            .when(self.show_playlist_save, |this| {
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .bg(rgba(0x000000b4))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(self.playlist_save_view.clone()),
                )
            })
            .when(self.show_bookmarks, |this| {
                this.child(centered_modal(self.bookmarks_view.clone(), 760.0, 0.82))
            })
            .when(self.show_subtitle_sync, |this| {
                this.child(centered_modal(self.subtitle_sync_view.clone(), 920.0, 0.86))
            })
            .when(self.show_subtitle_search, |this| {
                this.child(centered_modal(
                    self.subtitle_search_view.clone(),
                    860.0,
                    0.86,
                ))
            })
            .when(self.show_collections, |this| {
                this.child(centered_modal(self.collections_view.clone(), 900.0, 0.86))
            })
            .when(self.show_smart_rules, |this| {
                this.child(centered_modal(self.smart_rules_view.clone(), 760.0, 0.86))
            })
            .when(self.show_continue, |this| {
                this.child(centered_modal(self.continue_watching.clone(), 900.0, 0.86))
            })
            .when(self.show_about, |this| {
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .bg(rgba(0x000000b4))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .w(px(560.0))
                                .max_h(relative(0.86))
                                .bg(rgb(SURFACE))
                                .border_1()
                                .border_color(rgb(BORDER))
                                .rounded_lg()
                                .overflow_hidden()
                                .occlude()
                                .child(self.about.clone()),
                        ),
                )
            })
            .when(self.show_first_run, |this| {
                this.child(centered_modal(self.first_run_view.clone(), 860.0, 0.86))
            })
            .when(self.show_providers, |this| {
                this.child(centered_modal(self.provider_view.clone(), 720.0, 0.82))
            })
            .when(self.palette.read(cx).is_open(), |this| {
                this.child(self.palette.clone())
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

/// Open a path or folder with the desktop's default handler.
fn open_external(target: impl AsRef<std::ffi::OsStr>) -> Result<(), String> {
    std::process::Command::new("xdg-open")
        .arg(target.as_ref())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Could not open: {error}"))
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
    // RenderImage owns its pixels, so copy them and let the host recycle the
    // engine allocation after the handoff.
    let buffer = image::RgbaImage::from_raw(frame.width, frame.height, frame.bgra.clone())?;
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
        if let Err(error) = cx.text_system().add_fonts(crate::fonts::geist()) {
            crate::diag::warn(format_args!("Geist font registration failed: {error}"));
        }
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

fn add_library_folder(folders: &mut Vec<PathBuf>, path: PathBuf) -> bool {
    if folders.iter().any(|existing| existing == &path) {
        return false;
    }
    folders.push(path);
    true
}

#[cfg(test)]
mod library_folder_tests {
    use super::add_library_folder;
    use std::path::PathBuf;

    #[test]
    fn add_library_folder_adds_new_path() {
        let mut folders = Vec::new();
        let path = PathBuf::from("/media/movies");
        assert!(add_library_folder(&mut folders, path.clone()));
        assert_eq!(folders, vec![path]);
    }

    #[test]
    fn add_library_folder_ignores_duplicate() {
        let path = PathBuf::from("/media/movies");
        let mut folders = vec![path.clone()];
        assert!(!add_library_folder(&mut folders, path.clone()));
        assert_eq!(folders, vec![path]);
    }

    #[test]
    fn add_library_folder_handles_path_without_filename() {
        let path = PathBuf::from("/");
        let mut folders = Vec::new();
        assert!(add_library_folder(&mut folders, path.clone()));
        assert_eq!(folders, vec![path.clone()]);
        assert!(!add_library_folder(&mut folders, path.clone()));
        assert_eq!(folders.len(), 1);
    }
}

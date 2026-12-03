//! GPUI front-end.
//!
//! Native Windows titlebar (no custom-drawn caption), native window controls,
//! GPU-rendered video via `RenderImage`, and a compact solid HUD.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    div, img, point, prelude::*, px, relative, rgb, rgba, size, App, Application, Bounds,
    ClickEvent, ClipboardItem, Context, Entity, ExternalPaths, FocusHandle, Focusable, ImageSource,
    KeyDownEvent, MouseButton, MouseDownEvent, ObjectFit, Render, RenderImage, SharedString,
    TitlebarOptions, Window, WindowBackgroundAppearance, WindowBounds, WindowControlArea,
    WindowHandle, WindowKind, WindowOptions,
};
use image::Frame;
use smallvec::SmallVec;
use windows::Win32::Foundation::HWND;

use crate::ass_layout::RenderTarget;
use crate::bookmarks::BookmarkStore;
use crate::command_palette::{CommandPayload, CommandRegistry};
use crate::credentials::CredentialStore;
use crate::desktop_core::{self, OpenRequest};
use crate::diagnostics_bundle::EngineVersions;
use crate::engine::{TrackSelection, VideoFrame};
use crate::keymap::Action as KeymapAction;
use crate::library::{self, LocalMetadata, MediaKind};
use crate::library_collections::CollectionLibrary;
use crate::library_sources::{SourceDraft, SourceList};
use crate::library_ui::BrowserItem;
use crate::library_worker::{
    Command as LibraryCommand, Event as LibraryWorkerEvent, LibraryEntry, LibraryWorker,
};
use crate::magnet_ui::{MagnetConfig, MagnetId, MagnetSession, TorrentMetadata};
use crate::media_info_panel::MediaDetails;
use crate::media_keys::MediaCommand;
use crate::mini_player::{MiniAction, MiniMode, MiniPlayer, RestoreSnapshot, TrayMenuItem};
use crate::mpv::{MpvChapter, MpvTrack};
use crate::native_subtitle_bridge::NativeSubtitleBridge;
use crate::nfo_writer::{self, nfo_path_for_media};
use crate::osd::{self, OsdKind};
use crate::playback::{self, Playback, Resolved};
use crate::playback_errors::{self, RecoveryAction};
use crate::playback_session::{QueueItem, RepeatMode};
use crate::player;
use crate::playlist_io::{self, M3uEntry};
use crate::provider_config::{self, KeyPresence, Provider, ProviderConfig, TestErrorKind};
use crate::screenshot_gallery::{self, ScanLimits};
use crate::settings::{BackendKind, Settings};
use crate::settings_ui::PathKind;
use crate::settings_writer::{SettingsWriter, WriteKind, WriterEvent};
use crate::single_instance::{self, Instance};
use crate::smart_playlists::{self, SmartItem, SmartPlaylist, WatchMetadata};
use crate::smtc::Smtc;
use crate::subs;
use crate::subtitle_service::{self, Candidate};
use crate::taskbar::{self, TaskbarController, TaskbarState};
use crate::tool_updates::{self, Platform, ToolUpdateReport};
use crate::torrent::{self, TorrentResolved, TorrentServer};
use crate::track_model::SubtitleChoice;
use crate::ui_about::{AboutEvent, AboutInfo, AboutView};
use crate::ui_ass::{self, AssOverlay};
use crate::ui_auth::{AuthEvent, AuthPromptView};
use crate::ui_bookmarks::{BookmarksEvent, BookmarksView};
use crate::ui_collections::{CollectionsEvent, CollectionsView};
use crate::ui_command_palette::{CommandPaletteView, PaletteEvent};
use crate::ui_continue_watching::{ContinueEvent, ContinueWatchingView};
use crate::ui_error_dialog::{ErrorDialogEvent, ErrorDialogView};
use crate::ui_first_run::{FirstRunEvent, FirstRunView};
use crate::ui_frame_pump::FramePump;
use crate::ui_health::{HealthEvent, HealthView};
use crate::ui_keybindings::{KeybindingEvent, KeybindingsView};
use crate::ui_library::{LibraryEvent, LibraryView};
use crate::ui_library_sources::{SourceEvent, SourceListView};
use crate::ui_magnet::{MagnetEvent, MagnetPhase, MagnetView};
use crate::ui_media_tools::{MediaToolsEvent, MediaToolsView, ScreenshotPlan};
use crate::ui_metadata_edit::{MetadataEditEvent, MetadataEditView};
use crate::ui_mini::{MiniEvent, MiniView};
use crate::ui_open_dialog::{OpenDialogEvent, OpenDialogView, ValidationRequest};
use crate::ui_osd::OsdView;
use crate::ui_pip::PipVideo;
use crate::ui_playlist::{PlaylistEvent, PlaylistView};
use crate::ui_playlist_save::{
    PlaylistDialogMode, PlaylistFormat, PlaylistSaveEvent, PlaylistSaveView,
};
use crate::ui_provider_config::{ProviderConfigView, ProviderEvent};
use crate::ui_settings::{SettingsEvent, SettingsView};
use crate::ui_smart_rules::{PreviewCounts, SmartRuleEvent, SmartRulesView};
use crate::ui_smb_browser::{SmbBrowserEvent, SmbBrowserView};
use crate::ui_subtitle_search::{SubtitleSearchEvent, SubtitleSearchView};
use crate::ui_subtitle_sync::{SubtitleSyncEvent, SubtitleSyncView};
use crate::ui_track_menu::{TrackMenuEvent, TrackMenuView};
use crate::ui_update_banner::{UpdateBannerEvent, UpdateBannerView};
use crate::ui_upnp_browser::{UpnpBrowserEvent, UpnpBrowserView};
use crate::update_check::{self, ReleasePreference, UpdatePlan, Version};
use crate::update_install::Environment;
use crate::update_notification::UpdateState as NotificationUpdateState;
use crate::updater_service::{self, Transition, UpdateService, UpdaterPolicy};
use crate::video_adjust::MpvAdjustments;
use crate::watch_state_ui::WatchEntry;
use crate::win32_message::{MediaAction, MessageBridge, WindowMessage};
use crate::win32_tray::{self, TrayEvent, TrayIcon};
use crate::window_state::{DisplayState, Rect, WindowState};

const SURFACE: u32 = 0x1f1f1f;
const BORDER: u32 = 0x333333;
const TEXT: u32 = 0xfafafa;
const MUTED: u32 = 0x9a9a9a;
const ACCENT: u32 = 0xfafafa;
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
const ICON_RESET: &str = "\u{e72c}";
const ICON_CHECK: &str = "\u{e73e}";
const ICON_MINUS: &str = "\u{e738}";
const ICON_PLUS: &str = "\u{e710}";
const ICON_BLANK: &str = "";

const HUD_MAX_W: f32 = 820.0;
const HUD_MARGIN: f32 = 24.0;
/// Solid HUD panel plus its bottom margin: the mpv overlay stops here so it
/// can never cover the transport controls.
const VIDEO_BOTTOM_RESERVE: f32 = 112.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuId {
    Media,
    Playback,
    View,
    Help,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubmenuId {
    Audio,
    Subtitle,
    Chapters,
}

#[derive(Clone)]
struct FallbackRequest {
    path: PathBuf,
    title: String,
    start_at: f64,
    reason: String,
}

struct PendingOpen {
    path: PathBuf,
    title: String,
}

struct ResumePrompt {
    position: f64,
    session: bool,
    title: String,
}

#[derive(Debug, PartialEq, Eq)]
enum LibraryHostAction {
    Play(Vec<PathBuf>),
    Scan(PathBuf),
    ScanAll,
    Cancel,
    SetWatched(Vec<PathBuf>, bool),
    Reveal(PathBuf),
    Hide(Vec<PathBuf>),
    ManageSources,
    Close,
    Unavailable(&'static str),
}

fn library_event_action(event: LibraryEvent, watched: bool) -> LibraryHostAction {
    match event {
        LibraryEvent::Play(paths) => LibraryHostAction::Play(paths),
        LibraryEvent::Scan(path) => LibraryHostAction::Scan(path),
        LibraryEvent::ScanAll => LibraryHostAction::ScanAll,
        LibraryEvent::CancelScan => LibraryHostAction::Cancel,
        LibraryEvent::ToggleWatched(paths) => LibraryHostAction::SetWatched(paths, watched),
        LibraryEvent::RefreshMetadata(_) => {
            LibraryHostAction::Unavailable("metadata providers are not connected")
        }
        LibraryEvent::Match(_) => {
            LibraryHostAction::Unavailable("metadata matching is not connected")
        }
        LibraryEvent::Reveal(path) => LibraryHostAction::Reveal(path),
        LibraryEvent::Remove(paths) => LibraryHostAction::Hide(paths),
        LibraryEvent::ManageSources => LibraryHostAction::ManageSources,
        LibraryEvent::Close => LibraryHostAction::Close,
    }
}

/// Worker result for a remote open. `generation` is checked against the view's
/// current generation so a stale result can never reopen a replaced queue.
struct NetworkOpenResult {
    generation: u64,
    path: PathBuf,
    title: String,
    result: Result<Playback, String>,
}

struct QueueResolveResult {
    generation: u64,
    paths: Vec<PathBuf>,
}

struct TorrentOpenResult {
    generation: u64,
    result: Result<TorrentResolved, String>,
}

/// OS hotkeys already suppress repeats for discrete commands; only duplicated
/// APPCOMMAND events need our time gate. Held seek/volume must always repeat.
fn repeat_policy(action: MediaAction, is_repeat: bool) -> bool {
    match action {
        MediaAction::Hotkey(_) | MediaAction::VolumeUp | MediaAction::VolumeDown => false,
        _ => is_repeat,
    }
}

/// Return the drop paths when they represent a fresh drop. Both the GPUI drop
/// listener and the legacy WM_DROPFILES bridge can fire for one Explorer drop.
fn fresh_drop(
    last: Option<(Vec<PathBuf>, Instant)>,
    paths: Vec<PathBuf>,
    now: Instant,
) -> Option<Vec<PathBuf>> {
    if last.as_ref().is_some_and(|(previous, at)| {
        *previous == paths && now.duration_since(*at) < Duration::from_millis(750)
    }) {
        None
    } else {
        Some(paths)
    }
}

/// HWND-free routing decision for one Win32 message. `apply_shell_route` is the
/// only part that touches player state, so this enum is unit-testable.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ShellRoute {
    OpenRequests(Vec<OpenRequest>),
    OpenPaths(Vec<PathBuf>),
    Media(MediaAction),
}

/// A repeated discrete command within 250 ms is a held key, not a new press.
fn is_repeat_action(
    last: Option<(MediaAction, Instant)>,
    action: MediaAction,
    now: Instant,
) -> bool {
    last.is_some_and(|(last, at)| {
        last == action && now.duration_since(at) < Duration::from_millis(250)
    })
}

fn route_shell_message(message: WindowMessage) -> Option<ShellRoute> {
    match message {
        WindowMessage::Open(requests) if !requests.is_empty() => {
            Some(ShellRoute::OpenRequests(requests))
        }
        WindowMessage::DropFiles(paths) if !paths.is_empty() => Some(ShellRoute::OpenPaths(paths)),
        WindowMessage::Media(action) => Some(ShellRoute::Media(action)),
        // Empty handoffs/drops carry no actionable command.
        _ => None,
    }
}

fn configured_library_sources(settings: &Settings) -> SourceList {
    let mut sources = SourceList::new();
    for path in &settings.library_folders {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        let _ = sources.add(SourceDraft {
            path: path.clone(),
            name,
            ..SourceDraft::default()
        });
    }
    sources
}

/// Folders saved to settings: hidden and disabled sources must not be scanned
/// on the next start. Keeping this pure makes the persistence rule testable.
fn persisted_source_paths(list: &SourceList) -> Vec<PathBuf> {
    list.visible()
        .into_iter()
        .filter(|source| source.enabled)
        .map(|source| source.path.clone())
        .collect()
}

fn preview_counts(preview: &smart_playlists::Preview) -> PreviewCounts {
    PreviewCounts {
        total: preview.total,
        matched: preview.matched,
        returned: preview.returned,
    }
}

/// Shared scrim + panel frame for the host-driven UI views. Views own their
/// own content sizing; the host only supplies width and a height fraction.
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

/// Resolve parsed startup/handoff requests into the queue entries the player
/// already understands. Directories expand through the existing playlist
/// helper; a failed directory read is logged and skipped.
fn resolve_queue_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut queue = Vec::new();
    for path in paths {
        if path.is_dir() {
            let mut playlist = player::Playlist::default();
            match playlist.add_folder(&path) {
                Ok(_) => queue.extend(std::mem::take(&mut playlist.items)),
                Err(err) => crate::diag::warn(err),
            }
        } else if path.is_file() && player::is_playlist(&path) {
            match player::parse_m3u(&path) {
                Ok(items) => queue.extend(items),
                Err(_) => queue.push(path),
            }
        } else {
            queue.push(path);
        }
    }
    queue
}

fn open_requests_to_paths(requests: &[OpenRequest]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for request in requests {
        match request {
            OpenRequest::Directory(folder) => paths.push(folder.clone()),
            other => paths.extend(desktop_core::expand(other)),
        }
    }
    paths
}

/// Add the mini-mode switch to the shared tray menu model. The model itself
/// intentionally stays UI-free; the host owns this extra host-level item.
fn mini_tray_menu(mini: &MiniPlayer) -> Vec<TrayMenuItem> {
    let mut items = mini.tray_menu();
    let index = items
        .iter()
        .position(|item| item.action == MiniAction::Hide)
        .map_or(items.len(), |index| index + 1);
    items.insert(
        index,
        TrayMenuItem {
            action: MiniAction::ShowMini,
            label: "Switch to mini mode",
            enabled: mini.mode() != MiniMode::Mini,
            checked: mini.mode() == MiniMode::Mini,
        },
    );
    items
}

/// SMTC buttons share the media command set; seek buttons need the host's
/// existing seek handler rather than a Win32 bridge action.
fn smtc_media_action(command: MediaCommand) -> Option<MediaAction> {
    Some(match command {
        MediaCommand::PlayPause => MediaAction::PlayPause,
        MediaCommand::Stop => MediaAction::Stop,
        MediaCommand::Next => MediaAction::Next,
        MediaCommand::Previous => MediaAction::Previous,
        MediaCommand::VolumeUp => MediaAction::VolumeUp,
        MediaCommand::VolumeDown => MediaAction::VolumeDown,
        MediaCommand::Mute => MediaAction::Mute,
        MediaCommand::SeekForward | MediaCommand::SeekBack | MediaCommand::Fullscreen => {
            return None
        }
    })
}

fn display_state_for_bounds(bounds: WindowBounds) -> DisplayState {
    match bounds {
        WindowBounds::Windowed(_) => DisplayState::Normal,
        WindowBounds::Maximized(_) => DisplayState::Maximized,
        WindowBounds::Fullscreen(_) => DisplayState::Fullscreen,
    }
}

pub struct GpuiPlayer {
    playback: Option<Playback>,
    /// The decoded source (resolved stream URL for magnets), not the queue key.
    playing_source: Option<PathBuf>,
    overlay: Option<HWND>,
    settings: Settings,
    settings_writer: SettingsWriter,
    image: Option<Arc<RenderImage>>,
    /// Last frame removed from the view, waiting for a render to drop its
    /// GPUI atlas entry (closing playback has no Window handle).
    retired_image: Option<Arc<RenderImage>>,
    video_size: Option<(f32, f32)>,
    /// Draws at the decoder's frame cadence instead of every compositor tick.
    frame_pump: FramePump,
    subtitles: Option<subs::Subtitles>,
    native_subtitles: NativeSubtitleBridge,
    title: SharedString,
    paused: bool,
    error: Option<SharedString>,
    show_settings: bool,
    focus: FocusHandle,
    focused_once: bool,
    seek_drag: bool,
    seek_preview: Option<f32>,
    last_window_state_save: Instant,
    last_session_save: Instant,
    last_window_title: String,
    hwnd: Option<HWND>,
    playlist: Vec<PathBuf>,
    playlist_index: usize,
    torrent_server: Option<TorrentServer>,
    torrent_rx: Option<Receiver<TorrentOpenResult>>,
    torrent_status: Option<SharedString>,
    network_rx: Option<Receiver<NetworkOpenResult>>,
    network_status: Option<SharedString>,
    queue_rx: Option<Receiver<QueueResolveResult>>,
    /// Incremented whenever the queue or playback target changes; workers
    /// carry the value they were started with and stale results are dropped.
    open_generation: u64,
    last_drop: Option<(Vec<PathBuf>, Instant)>,
    open_menu: Option<MenuId>,
    show_queue: bool,
    show_library: bool,
    library: Entity<LibraryView>,
    library_worker: Option<LibraryWorker>,
    library_sources: SourceList,
    library_hidden: BTreeSet<PathBuf>,
    library_watched: BTreeMap<PathBuf, bool>,
    library_scans_pending: usize,
    sources_view: Entity<SourceListView>,
    show_sources: bool,
    metadata_view: Entity<MetadataEditView>,
    metadata_path: Option<PathBuf>,
    metadata_revision: u64,
    show_metadata: bool,
    provider_view: Entity<ProviderConfigView>,
    provider_config: ProviderConfig,
    show_providers: bool,
    collections_view: Entity<CollectionsView>,
    collection_library: CollectionLibrary,
    show_collections: bool,
    smart_rules_view: Entity<SmartRulesView>,
    show_smart_rules: bool,
    bookmarks_view: Entity<BookmarksView>,
    bookmark_store: BookmarkStore,
    show_bookmarks: bool,
    subtitle_sync_view: Entity<SubtitleSyncView>,
    show_subtitle_sync: bool,
    subtitle_search_view: Entity<SubtitleSearchView>,
    show_subtitle_search: bool,
    open_dialog_view: Entity<OpenDialogView>,
    show_open_dialog: bool,
    magnet_view: Entity<MagnetView>,
    magnet_session: MagnetSession,
    magnet_fetch: Option<MagnetId>,
    magnet_torrent: Option<TorrentResolved>,
    show_magnet: bool,
    pending_resume: Option<f64>,
    resume_autoplay: Option<f64>,
    resume_prompt: Option<ResumePrompt>,
    smb_browser_view: Entity<SmbBrowserView>,
    show_smb_browser: bool,
    upnp_browser_view: Entity<UpnpBrowserView>,
    show_upnp_browser: bool,
    playlist_save_view: Entity<PlaylistSaveView>,
    show_playlist_save: bool,
    health_view: Entity<HealthView>,
    show_health: bool,
    keybindings_view: Entity<KeybindingsView>,
    show_keybindings: bool,
    auth_view: Entity<AuthPromptView>,
    show_auth: bool,
    mini_view: Entity<MiniView>,
    show_mini: bool,
    pip_view: Entity<MiniView>,
    pip_video: Entity<PipVideo>,
    pip_window: Option<WindowHandle<MiniView>>,
    pip_open: bool,
    update_banner_view: Entity<UpdateBannerView>,
    show_update_banner: bool,
    first_run_view: Entity<FirstRunView>,
    show_first_run: bool,
    show_help: bool,
    notice: Option<SharedString>,
    volume_drag: bool,
    open_submenu: Option<SubmenuId>,
    show_media_info: bool,
    fallback_prompt: Option<FallbackRequest>,
    fallback_asked: bool,
    pending_open: Option<PendingOpen>,
    last_mpv_sync: Instant,
    ab_loop_a: Option<f64>,
    ab_loop_b: Option<f64>,
    message_bridge: Option<MessageBridge>,
    installed_hwnd: Option<HWND>,
    media_hotkeys: Option<crate::win32::MediaHotkeys>,
    last_media_action: Option<(MediaAction, Instant)>,
    smtc: Option<Smtc>,
    last_smtc_sync: Instant,
    tray: Option<TrayIcon>,
    tray_tried: bool,
    app_icon: Option<crate::win32::AppIcon>,
    tray_tooltip: String,
    mini: MiniPlayer,
    last_window_policy: Option<crate::mini_player::WindowPolicy>,
    was_focused: bool,
    taskbar: Option<TaskbarController>,
    window_state: WindowState,
    ass_overlay: Entity<AssOverlay>,
    /// Document changes are queued here because subtitle loads happen deep in
    /// the open path, which has no GPUI context.
    ass_pending: Option<Option<crate::ass::AssDocument>>,
    osd: Entity<OsdView>,
    track_menu: Entity<TrackMenuView>,
    show_track_menu: bool,
    playlist_view: Entity<PlaylistView>,
    playlist_shuffle: bool,
    settings_view: Entity<SettingsView>,
    media_tools: Entity<MediaToolsView>,
    show_media_tools: bool,
    error_dialog: Entity<ErrorDialogView>,
    show_error_dialog: bool,
    about: Entity<AboutView>,
    show_about: bool,
    palette: Entity<CommandPaletteView>,
    continue_watching: Entity<ContinueWatchingView>,
    show_continue: bool,
    watch_entries: Vec<WatchEntry>,
    last_toast_error: Option<SharedString>,
    last_toast_notice: Option<SharedString>,
    updater: Option<UpdateService>,
    update_plan: Option<UpdatePlan>,
    ready_update_path: Option<std::path::PathBuf>,
    about_update: NotificationUpdateState,
    manual_update_check: bool,
    tool_updates_rx: Option<Receiver<ToolUpdateReport>>,
    tool_report: Option<ToolUpdateReport>,
    tool_install_rx: Option<Receiver<Result<Vec<String>, String>>>,
    engine_versions: EngineVersions,
    tool_check_manual: bool,
}

impl Focusable for GpuiPlayer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl GpuiPlayer {
    pub fn new(cx: &mut Context<Self>, settings: Settings, window_state: WindowState) -> Self {
        let library_sources = configured_library_sources(&settings);
        let source_paths = library_sources
            .visible()
            .into_iter()
            .map(|source| source.path.clone())
            .collect();
        let library = cx.new(|_| LibraryView::new(source_paths));
        let sources_view = cx.new(|_| {
            SourceListView::with_sources(
                library_sources
                    .visible()
                    .into_iter()
                    .map(|source| source.path.clone()),
            )
        });
        let provider_config: ProviderConfig = settings
            .extras
            .get("provider_config")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default();
        let provider_view = cx.new(|_| ProviderConfigView::new(&provider_config));
        let collection_library: CollectionLibrary = settings
            .extras
            .get("collections")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default();
        let collections_view = cx.new(|_| CollectionsView::new());
        let smart_rules_view = cx.new(|_| SmartRulesView::new(SmartPlaylist::default()));
        let bookmarks_view = cx.new(|_| BookmarksView::new());
        let subtitle_sync_view = cx.new(|_| SubtitleSyncView::new());
        let subtitle_search_view = cx.new(|_| SubtitleSearchView::new());
        let open_dialog_view = cx.new(|_| OpenDialogView::new());
        let magnet_view = cx.new(MagnetView::new);
        let smb_browser_view = cx.new(|_| SmbBrowserView::new());
        let upnp_browser_view = cx.new(|_| UpnpBrowserView::new());
        let playlist_save_view = cx.new(|_| PlaylistSaveView::new());
        let health_view = cx.new(HealthView::new);
        let auth_view = cx.new(AuthPromptView::new);
        let mini_view = cx.new(MiniView::new);
        let pip_view = cx.new(MiniView::new);
        let pip_video = cx.new(PipVideo::new);
        let update_banner_view = cx.new(UpdateBannerView::new);
        let first_run_view = cx.new(|cx| {
            FirstRunView::new(
                cx,
                crate::first_run::FLOW_VERSION,
                crate::first_run::Health::detect(),
            )
        });
        let metadata_view = cx.new(|_| MetadataEditView::new(LocalMetadata::default(), 0));
        let keymap = settings.keymap();
        let keybindings_view = cx.new(|_| KeybindingsView::new(&keymap));
        let osd = cx.new(|_| OsdView::new());
        let track_menu = cx.new(|_| TrackMenuView::new());
        let playlist_view = cx.new(|_| PlaylistView::new());
        let settings_view = cx.new(|_| SettingsView::new(&settings, &keymap));
        let media_tools = cx.new(MediaToolsView::new);
        let error_dialog = cx.new(ErrorDialogView::new);
        let about = cx.new(|cx| AboutView::new(cx, AboutInfo::new(env!("CARGO_PKG_VERSION"))));
        let palette = cx.new(|_| CommandPaletteView::new());
        let continue_watching = cx.new(|_| ContinueWatchingView::new());
        let ass_overlay = cx.new(|_| AssOverlay::new());
        let bookmark_store = BookmarkStore::new();
        let updater = Some(UpdateService::new(
            UpdaterPolicy {
                current: Version::current(),
                preference: ReleasePreference::StableOnly,
                environment: Environment::windows(10, 0, u64::MAX),
                download_dir: Some(
                    crate::app_dirs::cache_dir()
                        .join("nova-player")
                        .join("updates"),
                ),
                ..UpdaterPolicy::default()
            },
            settings.update_notifications.clone(),
            Arc::new(updater_service::GithubReleaseChecker),
            Arc::new(crate::update_transport::UreqFetchTransport::new()),
            Arc::new(updater_service::SystemClock),
        ));
        let mut mini = MiniPlayer::default();
        mini.set_always_on_top(window_state.main.always_on_top);
        mini.observe_full(RestoreSnapshot::new(
            window_state.main.normal_bounds,
            window_state.main.display_state,
            window_state.main.always_on_top,
        ));
        let mut this = Self {
            playback: None,
            playing_source: None,
            overlay: None,
            settings,
            settings_writer: SettingsWriter::new(),
            image: None,
            retired_image: None,
            video_size: None,
            frame_pump: FramePump::new(),
            subtitles: None,
            native_subtitles: NativeSubtitleBridge::new(),
            title: "Nova Player".into(),
            paused: false,
            error: None,
            show_settings: false,
            focus: cx.focus_handle(),
            focused_once: false,
            seek_drag: false,
            seek_preview: None,
            last_window_state_save: Instant::now(),
            last_session_save: Instant::now(),
            last_window_title: String::new(),
            hwnd: None,
            playlist: Vec::new(),
            playlist_index: 0,
            torrent_server: None,
            torrent_rx: None,
            torrent_status: None,
            network_rx: None,
            network_status: None,
            queue_rx: None,
            open_generation: 0,
            last_drop: None,
            open_menu: None,
            show_queue: false,
            show_library: false,
            library,
            library_worker: None,
            library_sources,
            library_hidden: BTreeSet::new(),
            library_watched: BTreeMap::new(),
            library_scans_pending: 0,
            sources_view,
            show_sources: false,
            metadata_view,
            metadata_path: None,
            metadata_revision: 0,
            show_metadata: false,
            provider_view,
            provider_config,
            show_providers: false,
            collections_view,
            collection_library,
            show_collections: false,
            smart_rules_view,
            show_smart_rules: false,
            bookmarks_view,
            bookmark_store,
            show_bookmarks: false,
            subtitle_sync_view,
            show_subtitle_sync: false,
            subtitle_search_view,
            show_subtitle_search: false,
            open_dialog_view,
            show_open_dialog: false,
            magnet_view,
            magnet_session: MagnetSession::new(MagnetConfig::default()),
            magnet_fetch: None,
            magnet_torrent: None,
            show_magnet: false,
            pending_resume: None,
            resume_autoplay: None,
            resume_prompt: None,
            smb_browser_view,
            show_smb_browser: false,
            upnp_browser_view,
            show_upnp_browser: false,
            playlist_save_view,
            show_playlist_save: false,
            health_view,
            show_health: false,
            keybindings_view,
            show_keybindings: false,
            auth_view,
            show_auth: false,
            mini_view,
            show_mini: false,
            pip_view,
            pip_video,
            pip_window: None,
            pip_open: false,
            update_banner_view,
            show_update_banner: false,
            first_run_view,
            show_first_run: false,
            show_help: false,
            notice: None,
            volume_drag: false,
            open_submenu: None,
            show_media_info: false,
            fallback_prompt: None,
            fallback_asked: false,
            pending_open: None,
            last_mpv_sync: Instant::now(),
            ab_loop_a: None,
            ab_loop_b: None,
            message_bridge: None,
            installed_hwnd: None,
            media_hotkeys: None,
            last_media_action: None,
            smtc: None,
            last_smtc_sync: Instant::now(),
            tray: None,
            tray_tried: false,
            app_icon: None,
            tray_tooltip: String::new(),
            mini,
            last_window_policy: None,
            was_focused: true,
            taskbar: Some(TaskbarController::new(crate::win32::overlay_icons())),
            window_state,
            ass_overlay,
            ass_pending: None,
            osd,
            track_menu,
            show_track_menu: false,
            playlist_view,
            playlist_shuffle: false,
            settings_view,
            media_tools,
            show_media_tools: false,
            error_dialog,
            show_error_dialog: false,
            about,
            show_about: false,
            palette,
            continue_watching,
            show_continue: false,
            watch_entries: Vec::new(),
            last_toast_error: None,
            last_toast_notice: None,
            updater,
            update_plan: None,
            ready_update_path: None,
            about_update: NotificationUpdateState::Idle,
            manual_update_check: false,
            tool_updates_rx: None,
            tool_report: None,
            tool_install_rx: None,
            engine_versions: EngineVersions::default(),
            tool_check_manual: false,
        };
        // The platform window already exists when the root view is built, so
        // the overlay owner is available before the first media open.
        this.hwnd = crate::win32::find_main_window();
        if let Some(hwnd) = this.hwnd {
            this.ensure_message_bridge(hwnd);
        }
        // Command-line and Explorer "Open with" arguments go through the same
        // validated conversion as single-instance handoffs and drag/drop.
        let requests = desktop_core::parse_argv(std::env::args().skip(1)).ok();
        let queue = requests
            .as_deref()
            .map(open_requests_to_paths)
            .unwrap_or_default();
        if queue.is_empty() {
            if let Err(err) = desktop_core::parse_argv(std::env::args().skip(1)) {
                crate::diag::warn(format_args!("startup open arguments ignored: {err}"));
            }
            this.restore_session();
        } else {
            this.start_queue(queue);
        }
        this.start_library(cx);
        this.start_tool_update_check(false);
        // The service reports through a channel; poll it while the app is idle
        // so an automatic check still reaches the UI.
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(5))
                .await;
            if this
                .update(cx, |this, cx| {
                    this.poll_updater(cx);
                    this.poll_tool_updates(cx);
                    this.poll_tool_install(cx);
                })
                .is_err()
            {
                break;
            }
        })
        .detach();
        this
    }

    /// Mirror persistent error/notice text into the OSD and the error dialog.
    /// Detecting transitions here keeps every existing assignment site working.
    fn sync_toasts(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        if self.error != self.last_toast_error {
            self.last_toast_error = self.error.clone();
            if let Some(message) = self.error.clone() {
                let text = message.to_string();
                self.osd.update(cx, |view, cx| {
                    view.state_mut()
                        .post(&text, None, OsdKind::Error, osd::ERROR_DURATION, now);
                    view.tick(now, cx);
                });
                self.error_dialog.update(cx, |view, _| {
                    view.set_issue(playback_errors::classify(&text));
                });
                self.show_error_dialog = self.fallback_prompt.is_none();
            } else {
                self.error_dialog.update(cx, |view, _| view.dismiss());
                self.show_error_dialog = false;
            }
        }
        if self.notice != self.last_toast_notice {
            self.last_toast_notice = self.notice.clone();
            if let Some(message) = self.notice.clone() {
                let text = message.to_string();
                self.osd.update(cx, |view, cx| {
                    view.state_mut()
                        .post(&text, None, OsdKind::Info, osd::DEFAULT_DURATION, now);
                    view.tick(now, cx);
                });
            }
        }
        self.osd.update(cx, |view, cx| view.tick(now, cx));
    }

    fn dismiss_toast(&mut self, cx: &mut Context<Self>) {
        self.notice = None;
        self.osd.update(cx, |view, cx| {
            view.state_mut().dismiss();
            view.tick(Instant::now(), cx);
        });
    }

    // ---- track / subtitle popup ---------------------------------------------

    fn current_subtitle_choice(&self) -> SubtitleChoice {
        if self
            .playback
            .as_ref()
            .is_some_and(|playback| !playback.is_mpv())
        {
            return self
                .native_subtitles
                .selected()
                .cloned()
                .unwrap_or(SubtitleChoice::Off);
        }
        let Some(mpv) = self.playback.as_ref().and_then(Playback::mpv) else {
            return SubtitleChoice::Off;
        };
        let Some(id) = mpv.subtitle_track() else {
            return SubtitleChoice::Off;
        };
        let external = mpv
            .tracks()
            .into_iter()
            .find(|track| track.id == id && track.kind == "sub" && track.external);
        if let Some(track) = external {
            let source = self
                .playing_source
                .as_deref()
                .or_else(|| self.playlist.get(self.playlist_index).map(PathBuf::as_path));
            if let Some(candidate) = source.filter(|path| path.is_file()).and_then(|path| {
                subtitle_service::plan(path, &self.settings)
                    .into_iter()
                    .find(|candidate| candidate.path.to_string_lossy() == track.title.as_str())
            }) {
                return SubtitleChoice::External(candidate.id);
            }
        }
        SubtitleChoice::Embedded(id as u32)
    }

    fn feed_track_menu(&mut self, cx: &mut Context<Self>) {
        let mut media = self
            .playback
            .as_ref()
            .map(Playback::info)
            .cloned()
            .unwrap_or_default();
        if media.title.is_none() {
            media.title = self
                .playback
                .as_ref()
                .and_then(Playback::mpv)
                .map(|mpv| mpv.media_info())
                .filter(|info| !info.title.is_empty())
                .map(|info| info.title);
        }
        let source = self
            .playing_source
            .clone()
            .or_else(|| self.playlist.get(self.playlist_index).cloned());
        let externals: Vec<Candidate> = source
            .as_deref()
            .filter(|path| path.is_file())
            .map(|path| subtitle_service::plan(path, &self.settings))
            .unwrap_or_default();
        let missing: Vec<String> = externals
            .iter()
            .filter(|candidate| candidate.is_stale())
            .map(|candidate| candidate.id.clone())
            .collect();
        let mpv = self.playback.as_ref().and_then(Playback::mpv);
        let audio = match mpv.and_then(|mpv| mpv.audio_track()) {
            Some(id) => TrackSelection::Stream(id as u32),
            None => TrackSelection::Auto,
        };
        let subtitle = self.current_subtitle_choice();
        let chapter = mpv
            .and_then(|mpv| mpv.chapter())
            .map(|index| index as usize);
        let delay = mpv.map(|mpv| mpv.sub_delay()).unwrap_or(0.0);
        self.track_menu.update(cx, |view, cx| {
            view.set_media(&media, externals);
            view.set_missing_externals(missing);
            view.set_current(audio, subtitle, chapter, delay);
            cx.notify();
        });
    }

    fn subtitle_target(&self) -> RenderTarget {
        let (width, height) = self.video_size.unwrap_or((1280.0, 720.0));
        RenderTarget {
            width: f64::from(width.max(1.0)),
            height: f64::from(height.max(1.0)),
        }
    }

    fn apply_subtitle_choice(&mut self, choice: SubtitleChoice, cx: &mut Context<Self>) {
        let native = self
            .playback
            .as_ref()
            .is_some_and(|playback| !playback.is_mpv());
        match choice {
            SubtitleChoice::Off => {
                if let Some(mpv) = self.playback.as_mut().and_then(Playback::mpv_mut) {
                    mpv.select_subtitle_track(None);
                }
                if native {
                    let generation = self.native_subtitles.generation();
                    let _ = self.native_subtitles.clear(generation);
                }
                self.subtitles = None;
                self.queue_ass(None);
            }
            SubtitleChoice::Embedded(index) => {
                if native {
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
                    } else if let Err(error) = self.native_subtitles.select_track(
                        generation,
                        &SubtitleChoice::Embedded(index),
                        asset.as_deref(),
                        &style,
                        &position,
                        target,
                    ) {
                        let _ = self.native_subtitles.clear(generation);
                        self.notice = Some(error.to_string().into());
                    }
                    self.subtitles = None;
                    self.queue_ass(None);
                } else {
                    if let Some(mpv) = self.playback.as_mut().and_then(Playback::mpv_mut) {
                        mpv.select_subtitle_track(Some(index as i64));
                    }
                    self.subtitles = None;
                    self.queue_ass(None);
                }
            }
            SubtitleChoice::External(id) => {
                let source = self
                    .playing_source
                    .clone()
                    .or_else(|| self.playlist.get(self.playlist_index).cloned());
                let candidate = source
                    .as_deref()
                    .filter(|path| path.is_file())
                    .and_then(|path| {
                        subtitle_service::plan(path, &self.settings)
                            .into_iter()
                            .find(|candidate| candidate.id == id)
                    });
                match candidate {
                    Some(candidate) => {
                        if native {
                            let generation = self.native_subtitles.generation();
                            let style = self.settings.subtitle_style.clone();
                            let position = self.settings.subtitle_position.clone();
                            let target = self.subtitle_target();
                            match self.native_subtitles.select_track(
                                generation,
                                &SubtitleChoice::External(id),
                                Some(&candidate.path),
                                &style,
                                &position,
                                target,
                            ) {
                                Ok(()) => {
                                    self.subtitles = subs::load(&candidate.path).ok();
                                    self.queue_ass(None);
                                }
                                Err(error) => {
                                    let _ = self.native_subtitles.clear(generation);
                                    self.notice = Some(error.to_string().into());
                                }
                            }
                        } else {
                            let loaded = subs::load(&candidate.path).ok();
                            match loaded {
                                Some(subtitles) => {
                                    self.subtitles = Some(subtitles);
                                    self.queue_ass(ui_ass::document_from_path(&candidate.path));
                                    if let Some(mpv) =
                                        self.playback.as_mut().and_then(Playback::mpv_mut)
                                    {
                                        mpv.select_subtitle_track(None);
                                    }
                                }
                                None => {
                                    self.notice =
                                        Some("External subtitle is no longer available.".into())
                                }
                            }
                        }
                    }
                    None => self.notice = Some("External subtitle is no longer available.".into()),
                }
            }
        }
        self.feed_track_menu(cx);
        cx.notify();
    }

    fn cycle_subtitle(&mut self, step: isize, cx: &mut Context<Self>) {
        let choices = self.track_menu.read(cx).rows();
        let choices: Vec<_> = choices
            .into_iter()
            .filter(|row| row.enabled())
            .filter_map(|row| match row.kind {
                crate::ui_track_menu::TrackRowKind::Subtitle(choice) => Some(choice),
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
                    self.select_audio_track(Some(index as i64), cx)
                }
                TrackMenuEvent::SelectSubtitle { choice } => self.apply_subtitle_choice(choice, cx),
                TrackMenuEvent::ToggleSubtitle => {
                    if self.current_subtitle_choice() == SubtitleChoice::Off {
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
                        .and_then(Playback::mpv)
                        .and_then(|mpv| {
                            mpv.chapters()
                                .into_iter()
                                .find(|chapter| chapter.index as usize == index)
                        })
                        .map(|chapter| chapter.time);
                    match time {
                        Some(time) => self.goto_chapter(time, cx),
                        None => self.notice = Some("Chapter is no longer available.".into()),
                    }
                }
                TrackMenuEvent::CycleDelay { delta } => self.adjust_delay(true, delta, cx),
                TrackMenuEvent::OpenSubtitleSearch => {
                    self.notice = Some("Subtitle search is not connected in this view.".into());
                }
                TrackMenuEvent::Close => self.show_track_menu = false,
            }
        }
    }

    // ---- queue panel ---------------------------------------------------------

    fn feed_playlist(&mut self, cx: &mut Context<Self>) {
        let items: Vec<QueueItem> = self
            .playlist
            .iter()
            .map(|path| QueueItem::from_location(path.to_string_lossy()))
            .collect();
        let current = self.playlist_index;
        let playing = self.playback.is_some() && !self.paused;
        let duration = self.playback_duration();
        let repeat = if self.settings.loop_file {
            RepeatMode::One
        } else {
            RepeatMode::Off
        };
        let shuffle = self.playlist_shuffle;
        self.playlist_view.update(cx, |view, cx| {
            view.set_queue(items, current);
            view.set_playing(playing);
            view.set_repeat(repeat);
            view.set_shuffle(shuffle, 0);
            if duration > 0.0 {
                view.set_duration(current, duration);
            }
            cx.notify();
        });
    }

    fn drain_playlist_events(&mut self, cx: &mut Context<Self>) {
        let events = self.playlist_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                PlaylistEvent::Play(index) => {
                    if index < self.playlist.len() {
                        self.open_playlist_item(index);
                        self.feed_playlist(cx);
                    }
                }
                PlaylistEvent::Remove(indices) => {
                    let previous = self.playlist_index;
                    let (queue, current) = remove_queue_indices(
                        std::mem::take(&mut self.playlist),
                        previous,
                        &indices,
                    );
                    self.playlist = queue;
                    self.playlist_index = current;
                    if current != previous && current >= self.playlist.len() {
                        self.close_playback();
                        self.paused = true;
                    }
                    self.remember_current();
                    self.feed_playlist(cx);
                }
                PlaylistEvent::Reorder { from, to } => {
                    let previous = self.playlist_index;
                    reorder_queue(&mut self.playlist, from, to);
                    self.playlist_index = if previous == from {
                        to.min(self.playlist.len().saturating_sub(1))
                    } else if previous == to {
                        from
                    } else {
                        previous
                    };
                    self.remember_current();
                    self.feed_playlist(cx);
                }
                PlaylistEvent::ClearExceptCurrent => {
                    if let Some(current) = self.playlist.get(self.playlist_index).cloned() {
                        self.playlist = vec![current];
                        self.playlist_index = 0;
                        self.remember_current();
                        self.feed_playlist(cx);
                    }
                }
                PlaylistEvent::Sort(_) => {
                    let previous = self.playlist_index;
                    let order: Vec<usize> = self
                        .playlist_view
                        .read(cx)
                        .rows()
                        .into_iter()
                        .map(|row| row.index)
                        .collect();
                    if order.len() == self.playlist.len() {
                        self.playlist = reorder_by_indices(&self.playlist, &order);
                        self.playlist_index = order
                            .iter()
                            .position(|&index| index == previous)
                            .unwrap_or(0);
                        self.feed_playlist(cx);
                    }
                }
                PlaylistEvent::CycleRepeat => {
                    self.settings.loop_file = !self.settings.loop_file;
                    if let Some(playback) = &mut self.playback {
                        playback.set_loop_file(self.settings.loop_file);
                    }
                    self.settings_writer.submit(self.settings.clone());
                }
                PlaylistEvent::ToggleShuffle => {
                    self.playlist_shuffle = !self.playlist_shuffle;
                }
                PlaylistEvent::SaveAs => {
                    self.open_playlist_save_dialog(cx);
                }
                PlaylistEvent::Load => {
                    self.open_playlist_load_dialog(cx);
                }
                PlaylistEvent::Close => self.show_queue = false,
            }
        }
    }

    // ---- playlist save/load dialog ------------------------------------------

    fn playlist_save_entries(&self) -> Vec<M3uEntry> {
        self.playlist
            .iter()
            .map(|path| M3uEntry {
                location: path.clone(),
                title: path
                    .file_stem()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                duration: -1.0,
            })
            .collect()
    }

    fn open_playlist_save_dialog(&mut self, cx: &mut Context<Self>) {
        let entries = self.playlist_save_entries();
        self.playlist_save_view.update(cx, |view, cx| {
            view.set_mode(PlaylistDialogMode::Save);
            view.set_entry_count(entries.len());
            view.set_overwrite_warning(false);
            view.set_import_summary(crate::ui_playlist_save::ImportSummary {
                entries: 0,
                duplicates: 0,
            });
            cx.notify();
        });
        self.show_playlist_save = true;
        cx.notify();
    }

    fn open_playlist_load_dialog(&mut self, cx: &mut Context<Self>) {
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
                                .map(|e| crate::playlist_pls::PlsEntry {
                                    location: e.location.clone(),
                                    title: e.title.clone(),
                                    duration: if e.duration > 0.0 {
                                        e.duration as i64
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
                            for p in paths {
                                if self.playlist.contains(&p) {
                                    duplicates += 1;
                                    continue;
                                }
                                self.playlist.push(p);
                            }
                            self.feed_playlist(cx);
                            self.playlist_save_view.update(cx, |view, cx| {
                                view.set_import_summary(crate::ui_playlist_save::ImportSummary {
                                    entries: count,
                                    duplicates,
                                });
                                cx.notify();
                            });
                            self.notice = Some(format!("Loaded {} entries", count).into());
                            self.show_playlist_save = false;
                        }
                        Err(error) => self.error = Some(error.into()),
                    }
                }
                PlaylistSaveEvent::Browse => {
                    let mode = self.playlist_save_view.read(cx).mode();
                    match mode {
                        PlaylistDialogMode::Save => {
                            if let Some(path) = crate::file_dialogs::save_file(
                                "Save playlist",
                                "playlist.m3u8",
                                &[("Playlists", &["m3u8", "m3u", "pls"])],
                            ) {
                                self.playlist_save_view.update(cx, |view, cx| {
                                    view.set_path(&path);
                                    if let Some(fmt) = crate::ui_playlist_save::detect_format(&path)
                                    {
                                        view.set_format(fmt);
                                    }
                                    cx.notify();
                                });
                            }
                        }
                        PlaylistDialogMode::Load => {
                            if let Some(path) = crate::file_dialogs::open_file(
                                "Open playlist",
                                &[("Playlists", &["m3u8", "m3u", "pls"])],
                            ) {
                                self.playlist_save_view.update(cx, |view, cx| {
                                    view.set_path(&path);
                                    if let Some(fmt) = crate::ui_playlist_save::detect_format(&path)
                                    {
                                        view.set_format(fmt);
                                    }
                                    cx.notify();
                                });
                            }
                        }
                    }
                }
                PlaylistSaveEvent::ConfirmOverwrite => {
                    // Confirmed by view; next Save event carries the action.
                }
                PlaylistSaveEvent::Cancel => self.show_playlist_save = false,
            }
        }
    }

    // ---- bookmarks ----------------------------------------------------------

    fn open_bookmarks(&mut self, cx: &mut Context<Self>) {
        self.refresh_bookmarks(cx);
        self.show_bookmarks = true;
        cx.notify();
    }

    fn refresh_bookmarks(&mut self, cx: &mut Context<Self>) {
        let media = self
            .playing_source
            .as_ref()
            .map(|p| crate::bookmarks::media_key(&crate::player::path_key(p)));
        let position = self.playback.as_ref().map_or(0.0, Playback::position);
        let duration = self.playback_duration();
        let chapters = self
            .playback
            .as_ref()
            .and_then(Playback::mpv)
            .map(|m| {
                m.chapters()
                    .iter()
                    .map(|c| crate::bookmarks::Chapter {
                        title: c.title.clone(),
                        start_seconds: c.time.max(0.0),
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
                    self.seek_fraction_in_duration(position, cx);
                }
                BookmarksEvent::Add { label } => {
                    if let Some(path) = self.playing_source.clone() {
                        let key = crate::bookmarks::media_key(&crate::player::path_key(&path));
                        let position = self.playback.as_ref().map_or(0.0, Playback::position);
                        let input = crate::bookmarks::AddBookmark {
                            position_seconds: position,
                            duration_seconds: Some(self.playback_duration()).filter(|d| *d > 0.0),
                            label: Some(label).filter(|l| !l.trim().is_empty()),
                            created_at: std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs() as i64)
                                .unwrap_or(0),
                            chapter: None,
                        };
                        match self.bookmark_store.add(&key, input) {
                            Ok(_) => self.refresh_bookmarks(cx),
                            Err(error) => self.error = Some(error.to_string().into()),
                        }
                    }
                }
                BookmarksEvent::Rename { id, label } => {
                    if let Some(path) = self.playing_source.clone() {
                        let key = crate::bookmarks::media_key(&crate::player::path_key(&path));
                        match self.bookmark_store.rename(&key, id, &label) {
                            Ok(()) => self.refresh_bookmarks(cx),
                            Err(error) => self.error = Some(error.to_string().into()),
                        }
                    }
                }
                BookmarksEvent::Delete(id) => {
                    if let Some(path) = self.playing_source.clone() {
                        let key = crate::bookmarks::media_key(&crate::player::path_key(&path));
                        match self.bookmark_store.delete(&key, id) {
                            Ok(_) => self.refresh_bookmarks(cx),
                            Err(error) => self.error = Some(error.to_string().into()),
                        }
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
    }

    fn seek_fraction_in_duration(&mut self, position_secs: f64, cx: &mut Context<Self>) {
        if let Some(playback) = &mut self.playback {
            playback.seek(position_secs.max(0.0));
            self.notice = None;
            cx.notify();
        }
    }

    // ---- subtitle sync/search -----------------------------------------------

    fn open_subtitle_sync(&mut self, cx: &mut Context<Self>) {
        if let Some(subs) = &self.subtitles {
            let cues = subs.cues.clone();
            self.subtitle_sync_view.update(cx, |view, cx| {
                let _ = view.set_cues(&cues);
                view.set_current_time(self.playback.as_ref().map_or(0.0, Playback::position));
                cx.notify();
            });
        }
        self.show_subtitle_sync = true;
        cx.notify();
    }

    fn drain_subtitle_sync_events(&mut self, cx: &mut Context<Self>) {
        let events = self.subtitle_sync_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                SubtitleSyncEvent::Apply => {
                    let cues = self.subtitle_sync_view.read(cx).cues().to_vec();
                    let path = self
                        .subtitles
                        .as_ref()
                        .map(|s| s.path.clone())
                        .unwrap_or_default();
                    if let Ok(editor) = crate::subtitle_sync::SubtitleSync::new(&cues) {
                        let text = editor.export_srt();
                        if let Ok(new_subs) = crate::subs::from_text(&path, &text) {
                            self.subtitles = Some(new_subs);
                            self.notice = Some("Subtitle timing applied".into());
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
        if let Some(path) = self.playing_source.clone() {
            self.subtitle_search_view.update(cx, |view, cx| {
                view.set_media_path(&path);
                if let Some(name) = path.file_name() {
                    view.set_filename(&name.to_string_lossy());
                }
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
                SubtitleSearchEvent::Download(result) => {
                    self.notice = Some(format!("Subtitle selected: {}", result).into());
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
                _ => {}
            }
        }
    }

    // ---- SMB / UPnP browsers ------------------------------------------------

    fn open_smb_browser(&mut self, cx: &mut Context<Self>) {
        self.show_smb_browser = true;
        cx.notify();
    }

    fn drain_smb_browser_events(&mut self, cx: &mut Context<Self>) {
        let events = self.smb_browser_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                SmbBrowserEvent::Open(path) => {
                    self.open_requested(&path);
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
        self.show_upnp_browser = true;
        cx.notify();
    }

    fn drain_upnp_browser_events(&mut self, cx: &mut Context<Self>) {
        let events = self.upnp_browser_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                UpnpBrowserEvent::Play(url) => {
                    let path = PathBuf::from(url);
                    self.open_requested(&path);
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

    // ---- health / keybindings -----------------------------------------------

    fn open_health(&mut self, cx: &mut Context<Self>) {
        self.health_view.update(cx, |view, cx| {
            view.state_mut().set_loading();
            cx.notify();
        });
        self.show_health = true;
        cx.notify();
    }

    fn drain_health_events(&mut self, cx: &mut Context<Self>) {
        let events = self.health_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                HealthEvent::Close => self.show_health = false,
                HealthEvent::Rerun
                | HealthEvent::OpenSetting(_)
                | HealthEvent::ExportBundle
                | HealthEvent::CopySummary => {
                    self.notice = Some("Health action not wired in this build.".into());
                }
            }
        }
    }

    fn open_keybindings(&mut self, cx: &mut Context<Self>) {
        let keymap = self.settings.keymap();
        self.keybindings_view.update(cx, |view, cx| {
            view.set_keymap(&keymap);
            cx.notify();
        });
        self.show_keybindings = true;
        cx.notify();
    }

    fn drain_keybindings_events(&mut self, cx: &mut Context<Self>) {
        let events = self.keybindings_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                KeybindingEvent::Save => {
                    let payload = self.keybindings_view.read(cx).save_payload();
                    self.settings.keyboard_overrides = payload;
                    self.settings_writer.submit(self.settings.clone());
                    self.notice = Some("Keybindings saved".into());
                }
                KeybindingEvent::Reset(_)
                | KeybindingEvent::ResetAll
                | KeybindingEvent::Set { .. }
                | KeybindingEvent::Cancel => {
                    let payload = self.keybindings_view.read(cx).save_payload();
                    self.settings.keyboard_overrides = payload;
                    self.settings_writer.submit(self.settings.clone());
                }
                KeybindingEvent::Close => self.show_keybindings = false,
            }
        }
    }

    // ---- auth / mini / update / first-run -----------------------------------

    fn drain_auth_events(&mut self, cx: &mut Context<Self>) {
        let events = self.auth_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                AuthEvent::Submit { .. } | AuthEvent::Cancel => {
                    self.show_auth = false;
                }
            }
        }
    }

    fn drain_mini_events(&mut self, cx: &mut Context<Self>) {
        let events = self.mini_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                MiniEvent::Close | MiniEvent::Expand | MiniEvent::Hide => self.show_mini = false,
                MiniEvent::PlayPause => self.toggle_play(cx),
                MiniEvent::Next => self.next_media(cx),
                MiniEvent::Prev => self.prev_media(cx),
                MiniEvent::Seek(secs) => self.seek_fraction_in_duration(secs, cx),
                MiniEvent::Volume(v) => {
                    self.settings.volume = (v as f32).clamp(0.0, 1.0);
                    if let Some(playback) = &mut self.playback {
                        playback.set_volume(self.settings.volume);
                    }
                }
                MiniEvent::Mute => self.toggle_mute(cx),
                _ => {}
            }
        }
    }

    fn drain_update_banner_events(&mut self, cx: &mut Context<Self>) {
        let events = self.update_banner_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                UpdateBannerEvent::Hidden | UpdateBannerEvent::AutoDismissed => {
                    self.show_update_banner = false;
                }
                _ => {}
            }
        }
    }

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
                FirstRunEvent::Close | FirstRunEvent::Complete(_) => {
                    self.show_first_run = false;
                }
                _ => {}
            }
        }
    }

    // ---- settings panel ------------------------------------------------------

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
                        self.queue_ass(None);
                    }
                    self.settings_writer.submit(self.settings.clone());
                    self.settings_view
                        .update(cx, |view, _| view.set_keymap(&keymap));
                    self.notice = Some("Settings applied".into());
                }
                SettingsEvent::Reset => {
                    let defaults = Settings::default();
                    self.settings_writer.submit(defaults.clone());
                    self.settings = defaults.clone();
                    self.settings_view =
                        cx.new(|_| SettingsView::new(&defaults, &defaults.keymap()));
                    self.notice = Some("Settings reset to defaults".into());
                }
                SettingsEvent::Close => self.show_settings = false,
                SettingsEvent::ConfigureCredential(_) | SettingsEvent::ClearCredential(_) => {
                    self.notice = Some("Credential editing is not connected in this view.".into());
                }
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

    // ---- media tools panel ---------------------------------------------------

    fn screenshot_root(&self) -> PathBuf {
        self.settings.screenshot_dir.clone().unwrap_or_else(|| {
            std::env::var_os("USERPROFILE")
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
        let mpv_info = self
            .playback
            .as_ref()
            .and_then(Playback::mpv)
            .map(|mpv| mpv.media_info());
        let source = self
            .playing_source
            .clone()
            .or_else(|| self.playlist.get(self.playlist_index).cloned());
        let details = MediaDetails {
            container: mpv_info
                .as_ref()
                .map(|mpv| mpv.container.clone())
                .filter(|container| !container.is_empty()),
            selected_subtitle: self.current_subtitle_choice(),
            ..MediaDetails::default()
        };
        let (width, height) = self
            .video_size
            .map(|(width, height)| (width as u32, height as u32))
            .unwrap_or((info.width, info.height));
        // MpvAdjustments rejects sizes below 2; audio-only streams report 0x0.
        let (width, height) = (width.max(2), height.max(2));
        let delay = self
            .playback
            .as_ref()
            .and_then(Playback::mpv)
            .map(|mpv| mpv.sub_delay())
            .unwrap_or(0.0);
        let root = self.screenshot_root();
        // pathological / very large galleries are bounded by the view's limits.
        let screenshots =
            screenshot_gallery::scan(&root, ScanLimits::default()).unwrap_or_default();
        self.media_tools.update(cx, |view, cx| {
            view.set_media_info(&info, source.as_deref(), &details);
            view.set_adjustments(Some(MpvAdjustments::new(width, height)));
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
                MediaToolsEvent::ApplyAdjustments(options) => {
                    for (name, value) in options {
                        self.settings.mpv.insert(name, value);
                    }
                    self.settings_writer.submit(self.settings.clone());
                    self.notice = Some("Video adjustments will apply on the next open.".into());
                }
                MediaToolsEvent::ApplySubtitleStyle(style) => {
                    style.apply_to_mpv(&mut self.settings.mpv);
                    self.settings_writer.submit(self.settings.clone());
                    self.notice = Some("Subtitle style will apply on the next open.".into());
                }
                MediaToolsEvent::SetSubtitleDelay(delay) => {
                    if let Some(mpv) = self.playback.as_mut().and_then(Playback::mpv_mut) {
                        mpv.set_sub_delay(delay);
                    }
                }
                MediaToolsEvent::ApplyAudio(audio) => {
                    audio.apply_to_mpv(&mut self.settings.mpv);
                    self.settings_writer.submit(self.settings.clone());
                    self.notice = Some("Audio processing will apply on the next open.".into());
                }
                MediaToolsEvent::ScreenshotAction(plan) => match plan {
                    ScreenshotPlan::Open(plan) => {
                        if let Err(error) = open_external(&plan.path) {
                            self.error = Some(error.into());
                        }
                    }
                    ScreenshotPlan::Reveal(plan) => {
                        if let Err(error) = crate::win32::reveal_parent(&plan.path) {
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
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    self.notice = Some("Media information copied".into());
                }
                MediaToolsEvent::Close => self.show_media_tools = false,
            }
        }
    }

    // ---- playback error dialog ----------------------------------------------

    fn retry_failed_open(&mut self, cx: &mut Context<Self>) {
        self.show_error_dialog = false;
        self.error = None;
        if !self.playlist.is_empty() {
            self.open_playlist_item(self.playlist_index);
        }
        cx.notify();
    }

    fn switch_engine(&mut self, cx: &mut Context<Self>) {
        self.show_error_dialog = false;
        self.error = None;
        self.settings.backend = if self.settings.backend == BackendKind::Native {
            BackendKind::Auto
        } else {
            BackendKind::Native
        };
        self.settings_writer.submit(self.settings.clone());
        self.fallback_asked = true;
        if !self.playlist.is_empty() {
            self.open_playlist_item(self.playlist_index);
        }
        cx.notify();
    }

    fn drain_error_dialog_events(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let events = self.error_dialog.update(cx, |view, _| view.events());
        for event in events {
            match event {
                ErrorDialogEvent::Retry => self.retry_failed_open(cx),
                ErrorDialogEvent::SwitchEngine => self.switch_engine(cx),
                ErrorDialogEvent::OpenSettings => {
                    self.show_error_dialog = false;
                    self.error = None;
                    self.show_settings = true;
                }
                ErrorDialogEvent::CopyDiagnostics
                | ErrorDialogEvent::Action(RecoveryAction::CopyDiagnostics) => {
                    let text = self.error_dialog.read(cx).copy_text();
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    self.notice = Some("Diagnostics copied".into());
                }
                ErrorDialogEvent::Dismiss => {
                    self.show_error_dialog = false;
                    self.error = None;
                }
                ErrorDialogEvent::Action(action) => match action {
                    RecoveryAction::ChooseAnotherFile => {
                        self.show_error_dialog = false;
                        self.error = None;
                        self.open_file(window, cx);
                    }
                    RecoveryAction::InstallDependency(dependency) => {
                        if let Err(error) = open_external(dependency.install_url()) {
                            self.notice = Some(error.into());
                        }
                    }
                    RecoveryAction::CheckNetwork => {
                        self.notice = Some("Check your network connection and try again.".into());
                    }
                    RecoveryAction::OpenSettings => {
                        self.show_error_dialog = false;
                        self.error = None;
                        self.show_settings = true;
                    }
                    RecoveryAction::Retry => self.retry_failed_open(cx),
                    RecoveryAction::SwitchEngine => self.switch_engine(cx),
                    RecoveryAction::CopyDiagnostics => {}
                },
            }
        }
    }

    // ---- updates -------------------------------------------------------------

    fn set_about_update(&mut self, state: NotificationUpdateState, cx: &mut Context<Self>) {
        self.about_update = state.clone();
        self.about.update(cx, |view, cx| {
            view.state_mut().set_update(state);
            cx.notify();
        });
    }

    fn poll_updater(&mut self, cx: &mut Context<Self>) {
        let transitions = self
            .updater
            .as_ref()
            .map(UpdateService::drain)
            .unwrap_or_default();
        if transitions.is_empty() {
            return;
        }
        let mut manual = self.manual_update_check;
        for transition in transitions {
            match transition {
                Transition::Checking => {
                    self.set_about_update(NotificationUpdateState::Checking { token: 0 }, cx);
                }
                Transition::Available(plan) => {
                    crate::diag::info(format_args!("update available: {}", plan.tag));
                    self.update_plan = Some(plan.clone());
                    self.set_about_update(
                        NotificationUpdateState::Available { plan: plan.clone() },
                        cx,
                    );
                    self.notice = Some(format!("Nova Player {} is available", plan.latest).into());
                    manual = false;
                }
                Transition::UpToDate => {
                    crate::diag::info("update check: up to date");
                    self.update_plan = None;
                    self.set_about_update(NotificationUpdateState::UpToDate, cx);
                    if manual {
                        self.notice = Some("Nova Player is up to date".into());
                    }
                    manual = false;
                }
                Transition::Failed(class) => {
                    crate::diag::warn(format_args!("update check failed: {class}"));
                    self.update_plan = None;
                    let error: update_check::UpdateError = class.into();
                    self.set_about_update(NotificationUpdateState::Error { error }, cx);
                    if manual {
                        self.notice = Some("Nova Player update check failed".into());
                    }
                    manual = false;
                }
                Transition::Progress { .. } => {}
                Transition::Downloaded { version, path } => {
                    crate::diag::info(format_args!("update downloaded: {version}"));
                    self.ready_update_path = Some(std::path::PathBuf::from(&path));
                    if let Some(plan) = self.update_plan.clone() {
                        self.set_about_update(NotificationUpdateState::ReadyToInstall { plan }, cx);
                    }
                    self.notice = Some(format!("Nova Player {version} downloaded").into());
                    manual = false;
                }
                Transition::Idle { .. } => {}
            }
        }
        self.manual_update_check = manual;
        if let Some(snapshot) = self.updater.as_ref().map(UpdateService::snapshot) {
            if snapshot != self.settings.update_notifications {
                self.settings.update_notifications = snapshot;
                self.settings_writer.submit(self.settings.clone());
            }
        }
        cx.notify();
    }

    /// Launch the verified installer staged under Nova's updates folder.
    fn install_downloaded_update(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.ready_update_path.clone() else {
            self.notice = Some("No downloaded update is ready.".into());
            return;
        };
        let staged = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
            && path
                .components()
                .any(|component| component.as_os_str().eq_ignore_ascii_case("updates"));
        if !staged {
            self.notice = Some("The downloaded update is not in Nova's updates folder.".into());
            return;
        }
        match std::process::Command::new(&path)
            .args(crate::update_install::SETUP_ARGS)
            .spawn()
        {
            Ok(_) => cx.quit(),
            Err(error) => {
                crate::diag::info(format_args!("installer launch failed: {error}"));
                self.notice = Some("The installer could not be started.".into());
            }
        }
    }

    fn start_tool_update_check(&mut self, manual: bool) {
        if self.tool_updates_rx.is_some() {
            self.tool_check_manual |= manual;
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.tool_updates_rx = Some(rx);
        self.tool_check_manual = manual;
        std::thread::spawn(move || {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let installed = tool_updates::SystemInstalled;
            let latest = tool_updates::HttpLatestVersions::new();
            let report = tool_updates::check(
                &installed,
                &latest,
                if cfg!(windows) {
                    Platform::Windows
                } else {
                    Platform::Other
                },
                now,
            );
            let _ = tx.send(report);
        });
    }

    fn poll_tool_updates(&mut self, cx: &mut Context<Self>) {
        let received = self.tool_updates_rx.as_ref().map(|rx| rx.try_recv());
        match received {
            Some(Ok(report)) => {
                self.tool_updates_rx = None;
                self.tool_report = Some(report.clone());
                self.engine_versions = report.engines();
                let summary = report
                    .tools
                    .iter()
                    .map(crate::tool_updates::ToolUpdate::summary)
                    .collect::<Vec<_>>()
                    .join("; ");
                crate::diag::info(format_args!("backend tools: {summary}"));
                let engines = self.engine_versions.clone();
                let tools = report.tools.clone();
                self.about.update(cx, |view, cx| {
                    view.state_mut().set_engines(engines);
                    view.state_mut().set_tool_updates(tools);
                    cx.notify();
                });
                match report.notice() {
                    Some(notice) => {
                        crate::diag::info(format_args!("{notice}"));
                        self.notice = Some(notice.into());
                    }
                    None if self.tool_check_manual => {
                        self.notice = Some("Backend tools are up to date".into());
                    }
                    None => {}
                }
                self.tool_check_manual = false;
                cx.notify();
            }
            Some(Err(TryRecvError::Empty)) => {}
            Some(Err(TryRecvError::Disconnected)) => {
                self.tool_updates_rx = None;
                self.tool_check_manual = false;
            }
            None => {}
        }
    }

    /// Download and install every tool with a newer upstream build. The thread
    /// verifies each asset before replacing a file; the UI only sees the result.
    fn start_tool_install(&mut self, cx: &mut Context<Self>) {
        if self.tool_install_rx.is_some() {
            return;
        }
        let Some(report) = self.tool_report.clone() else {
            return;
        };
        let tools: Vec<crate::health_check::Tool> = report
            .tools
            .iter()
            .filter(|tool| tool.status == crate::tool_updates::ToolUpdateStatus::UpdateAvailable)
            .map(|tool| tool.tool)
            .filter(|tool| {
                matches!(
                    tool,
                    crate::health_check::Tool::YtDlp
                        | crate::health_check::Tool::Rqbit
                        | crate::health_check::Tool::Ffmpeg
                )
            })
            .collect();
        if tools.is_empty() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.tool_install_rx = Some(rx);
        self.about.update(cx, |view, cx| {
            view.state_mut()
                .set_tool_status(Some("Updating tools…".into()));
            cx.notify();
        });
        std::thread::spawn(move || {
            let http = crate::update_transport::ToolHttp::new();
            let dir = match std::env::current_exe()
                .ok()
                .and_then(|exe| crate::runtime::install_dir(&exe).ok())
            {
                Some(dir) => dir,
                None => {
                    let _ = tx.send(Err("Nova's tools folder is not writable".into()));
                    return;
                }
            };
            let mut updated = Vec::new();
            for tool in tools {
                match crate::tool_install::update_tool(&http, tool, &dir) {
                    Ok(line) => updated.push(line),
                    Err(error) => {
                        let _ = tx.send(Err(format!(
                            "{}: {error}",
                            crate::tool_install::tool_label(tool)
                        )));
                        return;
                    }
                }
            }
            crate::runtime::prepend_tools_to_path(&dir);
            let _ = tx.send(Ok(updated));
        });
    }

    fn poll_tool_install(&mut self, cx: &mut Context<Self>) {
        let received = self.tool_install_rx.as_ref().map(|rx| rx.try_recv());
        match received {
            Some(Ok(Ok(updated))) => {
                self.tool_install_rx = None;
                let summary = updated.join(", ");
                crate::diag::info(format_args!("updated backend tools: {summary}"));
                self.notice = Some(format!("Updated {summary}").into());
                self.about.update(cx, |view, cx| {
                    view.state_mut()
                        .set_tool_status(Some(format!("Updated {summary}")));
                    cx.notify();
                });
                self.start_tool_update_check(false);
                cx.notify();
            }
            Some(Ok(Err(error))) => {
                self.tool_install_rx = None;
                crate::diag::info(format_args!("backend tool update failed: {error}"));
                self.notice = Some(format!("Tool update failed: {error}").into());
                self.about.update(cx, |view, cx| {
                    view.state_mut()
                        .set_tool_status(Some(format!("Failed: {error}")));
                    cx.notify();
                });
                cx.notify();
            }
            Some(Err(TryRecvError::Empty)) => {}
            Some(Err(TryRecvError::Disconnected)) => {
                self.tool_install_rx = None;
            }
            None => {}
        }
    }

    // ---- about dialog --------------------------------------------------------

    fn open_about(&mut self, cx: &mut Context<Self>) {
        self.open_menu = None;
        self.open_submenu = None;
        let engines = self.engine_versions.clone();
        let update = self.about_update.clone();
        self.about.update(cx, |view, cx| {
            view.state_mut().set_engines(engines);
            view.state_mut().set_update(update);
            cx.notify();
        });
        self.start_tool_update_check(false);
        self.show_about = true;
        self.show_help = false;
        cx.notify();
    }

    fn drain_about_events(&mut self, cx: &mut Context<Self>) {
        let events = self.about.update(cx, |view, _| view.events());
        for event in events {
            match event {
                AboutEvent::OpenReleasePage => {
                    let url = self
                        .update_plan
                        .as_ref()
                        .map(|plan| plan.release_page.clone())
                        .filter(|url| update_check::validate_release_page(url).is_ok())
                        .unwrap_or_else(|| {
                            self.about.read(cx).state().info().links.releases.clone()
                        });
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
                        playback::backend_label(&self.settings),
                        self.about.read(cx).state().status()
                    );
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    self.notice = Some("Version information copied".into());
                }
                AboutEvent::CheckUpdates => {
                    self.manual_update_check = true;
                    self.set_about_update(NotificationUpdateState::Checking { token: 0 }, cx);
                    if let Some(updater) = &self.updater {
                        let _ = updater.check_now();
                    }
                    self.start_tool_update_check(true);
                    self.notice = Some("Checking for updates".into());
                }
                AboutEvent::UpdateTools => {
                    self.notice = Some("Updating backend tools…".into());
                    self.start_tool_install(cx);
                }
                AboutEvent::DownloadUpdate => {
                    if let Some(updater) = &self.updater {
                        let _ = updater.download();
                    }
                    if let Some(plan) = self.update_plan.clone() {
                        self.set_about_update(NotificationUpdateState::Downloading { plan }, cx);
                    }
                    self.notice = Some("Downloading update…".into());
                }
                AboutEvent::InstallUpdate => self.install_downloaded_update(cx),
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
                        self.settings_writer.submit(self.settings.clone());
                        self.set_about_update(NotificationUpdateState::Idle, cx);
                        self.notice = Some("This version will be ignored".into());
                    }
                }
                AboutEvent::ExportDiagnostics => {
                    self.notice = Some("Diagnostics export is not connected in this view.".into());
                }
                AboutEvent::Close => self.show_about = false,
            }
        }
    }

    // ---- command palette -----------------------------------------------------

    fn open_palette(&mut self, cx: &mut Context<Self>) {
        let mut registry = CommandRegistry::new();
        registry.set_recent_files(self.settings.recent_files.iter().map(PathBuf::from));
        registry.set_library_items(self.playlist.iter().map(|path| (path.clone(), None)));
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
                        CommandPayload::Action(action) => self.dispatch_action(action, window, cx),
                        CommandPayload::RecentFile(path) | CommandPayload::LibraryItem(path) => {
                            self.start_queue(vec![path.clone()]);
                            self.settings.push_recent_file(path.to_string_lossy());
                        }
                        CommandPayload::SettingKey(_) => self.show_settings = true,
                    }
                    self.settings_writer.submit(self.settings.clone());
                    self.palette.update(cx, |view, _| view.close());
                }
                PaletteEvent::Close => self.palette.update(cx, |view, _| view.close()),
                PaletteEvent::QueryChanged(_) => {}
            }
        }
    }

    fn cycle_track(&mut self, audio: bool, forward: bool, cx: &mut Context<Self>) {
        let (ids, current) = {
            let Some(mpv) = self.playback.as_ref().and_then(Playback::mpv) else {
                return;
            };
            let kind = if audio { "audio" } else { "sub" };
            let ids: Vec<i64> = mpv
                .tracks()
                .into_iter()
                .filter(|track| track.kind == kind)
                .map(|track| track.id)
                .collect();
            let current = if audio {
                mpv.audio_track()
            } else {
                mpv.subtitle_track()
            };
            (ids, current)
        };
        if ids.is_empty() {
            return;
        }
        let at = current
            .and_then(|id| ids.iter().position(|candidate| *candidate == id))
            .unwrap_or(0);
        let step = if forward { 1isize } else { -1 };
        let next = ids[(at as isize + step).rem_euclid(ids.len() as isize) as usize];
        if audio {
            self.select_audio_track(Some(next), cx);
        } else {
            self.select_subtitle_track(Some(next), cx);
        }
    }

    fn cycle_chapter(&mut self, forward: bool, cx: &mut Context<Self>) {
        let chapters = self
            .playback
            .as_ref()
            .and_then(Playback::mpv)
            .map(|mpv| mpv.chapters())
            .unwrap_or_default();
        if chapters.is_empty() {
            return;
        }
        let current = self
            .playback
            .as_ref()
            .and_then(Playback::mpv)
            .and_then(|mpv| mpv.chapter())
            .unwrap_or(0) as usize;
        let step = if forward { 1isize } else { -1 };
        let next = (current as isize + step).clamp(0, chapters.len() as isize - 1) as usize;
        self.goto_chapter(chapters[next].time, cx);
    }

    fn dispatch_action(
        &mut self,
        action: KeymapAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            KeymapAction::PlayPause => self.toggle_play(cx),
            KeymapAction::Stop => self.stop_playback(cx),
            KeymapAction::SeekBack => self.seek_by(-5.0, cx),
            KeymapAction::SeekForward => self.seek_by(5.0, cx),
            KeymapAction::SeekBackFine => self.seek_by(-1.0, cx),
            KeymapAction::SeekForwardFine => self.seek_by(1.0, cx),
            KeymapAction::VolumeUp => self.set_volume(0.05, cx),
            KeymapAction::VolumeDown => self.set_volume(-0.05, cx),
            KeymapAction::Mute => self.toggle_mute(cx),
            KeymapAction::Fullscreen => window.toggle_fullscreen(),
            KeymapAction::NextTrack => self.cycle_track(true, true, cx),
            KeymapAction::PreviousTrack => self.cycle_track(true, false, cx),
            KeymapAction::NextChapter => self.cycle_chapter(true, cx),
            KeymapAction::PreviousChapter => self.cycle_chapter(false, cx),
            KeymapAction::PlaylistNext => self.next_media(cx),
            KeymapAction::PlaylistPrevious => self.prev_media(cx),
            KeymapAction::LibrarySearch => {
                self.show_library = true;
                self.show_queue = false;
            }
            KeymapAction::SpeedSlower => self.nudge_speed(1.0 / 1.1, cx),
            KeymapAction::SpeedFaster => self.nudge_speed(1.1, cx),
            KeymapAction::SpeedNormal => self.set_speed_value(1.0, cx),
            KeymapAction::OpenFile => self.open_file(window, cx),
            KeymapAction::OpenMagnet => self.open_source_dialog(cx),
            KeymapAction::ToggleQueue => self.toggle_queue(cx),
            KeymapAction::ShowHelp => {
                self.show_help = true;
                self.show_settings = false;
            }
            KeymapAction::OpenSettings => self.show_settings = true,
            KeymapAction::CloseOverlay => {
                self.show_track_menu = false;
                self.show_media_tools = false;
                self.show_error_dialog = false;
                self.show_about = false;
                self.show_continue = false;
                self.show_settings = false;
                self.show_help = false;
                self.show_media_info = false;
                self.show_queue = false;
                self.show_library = false;
                self.show_sources = false;
                self.show_metadata = false;
                self.show_providers = false;
                self.show_collections = false;
                self.show_smart_rules = false;
                self.close_menus();
            }
            KeymapAction::Screenshot => self.screenshot(cx),
            KeymapAction::Quit => {
                self.remember_current();
                cx.quit();
            }
        }
        cx.notify();
    }

    // ---- continue watching ---------------------------------------------------

    fn feed_continue_watching(&mut self, cx: &mut Context<Self>) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let entries = self.watch_entries.clone();
        self.continue_watching.update(cx, |view, cx| {
            view.set_entries(entries);
            view.set_options(crate::watch_state_ui::ListOptions {
                cap: crate::watch_state_ui::DEFAULT_LIST_CAP,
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
                    if self.watch_entries.iter().any(|entry| entry.key == key) {
                        self.start_queue(vec![PathBuf::from(key)]);
                        self.show_continue = false;
                    }
                }
                ContinueEvent::OpenLibrary => {
                    if !self.settings.library_enabled {
                        self.notice = Some("Library is disabled in settings.".into());
                    } else {
                        self.show_library = true;
                        self.show_continue = false;
                    }
                }
                ContinueEvent::MarkWatched(_)
                | ContinueEvent::ResetProgress(_)
                | ContinueEvent::RemoveFromList(_) => {
                    self.notice = Some("Watch-state edits are not connected in this view.".into());
                }
                ContinueEvent::Close => self.show_continue = false,
            }
        }
    }

    fn ensure_message_bridge(&mut self, hwnd: HWND) {
        if self.message_bridge.is_some() {
            return;
        }
        match MessageBridge::install(hwnd) {
            Ok(bridge) => {
                self.message_bridge = Some(bridge);
                if let Err(err) = single_instance::mark_main_window(hwnd) {
                    crate::diag::warn(format_args!(
                        "could not tag the primary window for handoff: {err}"
                    ));
                }
                self.media_hotkeys = Some(crate::win32::register_media_hotkeys(hwnd));
                // SMTC binds to the same HWND and must be constructed on its
                // UI thread, right after the message bridge owns the subclass.
                match Smtc::new(hwnd) {
                    Ok(smtc) => self.smtc = Some(smtc),
                    Err(err) => crate::diag::warn(format_args!("SMTC unavailable: {err}")),
                }
            }
            Err(err) => crate::diag::error(format_args!(
                "could not install the window message bridge: {err}"
            )),
        }
    }

    fn ensure_tray(&mut self, hwnd: HWND) {
        if self.tray_tried {
            return;
        }
        self.tray_tried = true;
        if self.app_icon.is_none() {
            self.app_icon = crate::win32::AppIcon::load();
        }
        let Some(icon) = self.app_icon.as_ref() else {
            crate::diag::warn("no application icon available for the tray");
            return;
        };
        match TrayIcon::new(hwnd, icon.handle(), "Nova Player") {
            Ok(tray) => {
                self.tray = Some(tray);
                self.tray_tooltip = self.tooltip_text();
                if let Some(tray) = self.tray.as_mut() {
                    let _ = tray.update(icon.handle(), &self.tray_tooltip);
                }
            }
            Err(err) => crate::diag::warn(format_args!("could not install tray icon: {err}")),
        }
    }

    fn tooltip_text(&self) -> String {
        let transport = self.mini.transport();
        if transport.current_track.is_none() {
            "Nova Player".to_owned()
        } else {
            format!(
                "Nova Player\n{}\n{}",
                transport.title_label(),
                transport.time_label()
            )
        }
    }

    fn current_transport(&self) -> crate::mini_player::TransportState {
        let mut transport = self.mini.transport().clone();
        let track = self
            .playing_source
            .clone()
            .or_else(|| self.playlist.get(self.playlist_index).cloned());
        transport.set_track(track);
        transport.title = self.title.to_string();
        transport.playing = self.playback.is_some() && !self.paused;
        transport.position_secs = self
            .playback
            .as_ref()
            .map(Playback::position)
            .unwrap_or(0.0);
        transport.duration_secs = self
            .playback
            .as_ref()
            .map(Playback::duration)
            .unwrap_or(0.0);
        transport.volume = self.settings.volume;
        transport.muted = self.settings.muted;
        transport
    }

    fn queue_ass(&mut self, document: Option<crate::ass::AssDocument>) {
        self.ass_pending = Some(document);
    }

    fn sync_mini_transport(&mut self, cx: &mut Context<Self>) {
        let transport = self.current_transport();
        *self.mini.transport_mut() = transport.clone();
        self.mini_view
            .update(cx, |view, cx| view.set_transport(transport.clone(), cx));
        if self.pip_open {
            self.pip_view
                .update(cx, |view, cx| view.set_transport(transport, cx));
        }
        let tooltip = self.tooltip_text();
        if tooltip == self.tray_tooltip {
            return;
        }
        let icon = self.app_icon.as_ref().map(|icon| icon.handle());
        if let (Some(tray), Some(icon)) = (self.tray.as_mut(), icon) {
            if let Err(err) = tray.update(icon, &tooltip) {
                crate::diag::warn(format_args!("tray tooltip update failed: {err}"));
            }
        }
        self.tray_tooltip = tooltip;
    }

    /// Picture-in-picture is a second, borderless window that keeps showing the
    /// live frame while the main player stays where it is (or is minimized).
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
                #[cfg(windows)]
                if let Some(hwnd) = crate::win32::find_window_by_title("Nova Player PiP") {
                    crate::win32::set_topmost(hwnd);
                }
                self.notice = Some("Picture in picture opened (Alt+P to close)".into());
            }
            Err(err) => {
                crate::diag::warn(format_args!("picture in picture unavailable: {err}"));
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
                MiniEvent::Seek(fraction) => self.seek_fraction_in_duration(fraction, cx),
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

    fn observe_full_window(&mut self, window: &Window) {
        let bounds = self
            .hwnd
            .and_then(crate::win32::window_geometry)
            .map(|[x, y, w, h]| Rect::new(x, y, w, h))
            .or(self.window_state.main.normal_bounds);
        self.mini.observe_full(RestoreSnapshot::new(
            bounds,
            display_state_for_bounds(window.window_bounds()),
            self.mini.always_on_top(),
        ));
    }

    fn apply_mini_action(
        &mut self,
        action: MiniAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(action, MiniAction::Hide | MiniAction::ShowMini)
            && self.mini.mode() == MiniMode::Full
        {
            self.observe_full_window(window);
        }
        let restore = self.mini.apply(action);
        if let Some(hwnd) = self.hwnd {
            let policy = self.mini.window_policy();
            crate::win32::apply_window_policy(hwnd, policy);
            self.last_window_policy = Some(policy);
            match action {
                MiniAction::Show | MiniAction::RestoreFull => {
                    if let Some(snapshot) = restore.as_ref() {
                        if let Some(bounds) = snapshot.bounds {
                            crate::win32::set_window_geometry(
                                hwnd,
                                bounds.x,
                                bounds.y,
                                bounds.width,
                                bounds.height,
                            );
                        }
                    }
                    // GPUI owns the fullscreen transition so winit keeps its
                    // restore bounds; the snapshot only records the intent.
                    if action == MiniAction::RestoreFull
                        && restore
                            .as_ref()
                            .is_some_and(|snapshot| snapshot.return_to_fullscreen)
                        && !matches!(window.window_bounds(), WindowBounds::Fullscreen(_))
                    {
                        window.toggle_fullscreen();
                    }
                    window.focus(&self.focus);
                    window.activate_window();
                }
                MiniAction::ShowMini => {
                    let monitors = crate::win32::monitor_infos();
                    if let Some(mini) = self
                        .window_state
                        .restore_mini(&monitors, crate::win32::system_scale())
                    {
                        let bounds = mini.bounds;
                        crate::win32::set_window_geometry(
                            hwnd,
                            bounds.x,
                            bounds.y,
                            bounds.width,
                            bounds.height,
                        );
                    }
                }
                MiniAction::Hide => crate::win32::hide_window(hwnd),
                _ => {}
            }
        }
        match action {
            MiniAction::PlayPause | MiniAction::Next | MiniAction::Previous | MiniAction::Mute => {
                let media = match action {
                    MiniAction::PlayPause => MediaAction::PlayPause,
                    MiniAction::Next => MediaAction::Next,
                    MiniAction::Previous => MediaAction::Previous,
                    _ => MediaAction::Mute,
                };
                self.dispatch_media_action(media, window, cx);
            }
            MiniAction::OpenFile => self.open_file(window, cx),
            MiniAction::Settings => self.show_settings = true,
            MiniAction::Quit => {
                self.remember_current();
                cx.quit();
            }
            _ => {}
        }
        cx.notify();
    }

    fn poll_tray(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let event = match self.tray.as_mut() {
            Some(tray) => match tray.poll() {
                Ok(event) => event,
                Err(err) => {
                    crate::diag::warn(format_args!("tray poll failed: {err}"));
                    None
                }
            },
            None => None,
        };
        let Some(hwnd) = self.hwnd else {
            return;
        };
        match event {
            Some(TrayEvent::Activate) => self.apply_mini_action(MiniAction::Show, window, cx),
            Some(TrayEvent::ContextMenu) => {
                let menu = mini_tray_menu(&self.mini);
                match win32_tray::show_context_menu(hwnd, &menu, None) {
                    Ok(Some(action)) => self.apply_mini_action(action, window, cx),
                    Ok(None) => {}
                    Err(err) => crate::diag::warn(format_args!("tray context menu failed: {err}")),
                }
            }
            None => {}
        }
    }

    fn sync_smtc(&mut self) {
        let Some(smtc) = self.smtc.as_ref() else {
            return;
        };
        if self.last_smtc_sync.elapsed() >= Duration::from_millis(500) {
            let transport = self.current_transport();
            smtc.update_transport(&transport, "", "");
            self.last_smtc_sync = Instant::now();
        }
    }

    fn drain_smtc(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let commands: Vec<MediaCommand> = {
            let Some(smtc) = self.smtc.as_ref() else {
                return;
            };
            let mut commands = Vec::new();
            while let Ok(command) = smtc.try_recv_command() {
                commands.push(command);
            }
            commands
        };
        for command in commands {
            if let Some(action) = smtc_media_action(command) {
                self.dispatch_media_action(action, window, cx);
            } else if command == MediaCommand::SeekForward {
                self.seek_by(5.0, cx);
            } else if command == MediaCommand::SeekBack {
                self.seek_by(-5.0, cx);
            }
        }
    }

    fn drain_settings_writer_events(&mut self) {
        for event in self.settings_writer.drain_events() {
            if let WriterEvent::Failed { kind, error, .. } = event {
                let target = match kind {
                    WriteKind::Settings => "settings",
                    WriteKind::WindowState => "window state",
                };
                crate::diag::error(format_args!("could not save {target}: {error}"));
                self.notice = Some(format!("Could not save {target}: {error}").into());
            }
        }
    }

    fn save_window_state(&mut self, window: &Window) {
        let always_on_top = self.mini.always_on_top();
        let mut changed = self.window_state.main.always_on_top != always_on_top;

        if self.mini.mode() == MiniMode::Full {
            let bounds = window.window_bounds();
            let display_state = display_state_for_bounds(bounds);
            if self.window_state.main.display_state != display_state {
                self.window_state.main.display_state = display_state;
                changed = true;
            }
            if matches!(bounds, WindowBounds::Windowed(_)) {
                if let Some([x, y, w, h]) = self.hwnd.and_then(crate::win32::window_geometry) {
                    let rect = Rect::new(x, y, w, h);
                    if self.window_state.main.normal_bounds != Some(rect) {
                        self.window_state.main.normal_bounds = Some(rect);
                        self.window_state.main.monitor = crate::win32::monitor_info_for_rect(rect);
                        changed = true;
                    }
                }
            }
            let scale = window.scale_factor();
            if (self.window_state.main.dpi_scale - scale).abs() > f32::EPSILON {
                self.window_state.main.dpi_scale = scale;
                changed = true;
            }
        }

        if changed {
            self.window_state.main.always_on_top = always_on_top;
            self.settings_writer
                .submit_window_state(self.window_state.clone());
        }
    }

    fn start_library(&mut self, cx: &mut Context<Self>) {
        if !self.settings.library_enabled {
            self.library.update(cx, |view, _| {
                view.set_error(Some("Library is disabled in settings.".into()));
            });
            return;
        }
        let worker = match LibraryWorker::spawn(crate::library_worker::db_path(), &self.settings) {
            Ok(worker) => worker,
            Err(error) => {
                self.library.update(cx, |view, _| {
                    view.set_error(Some(format!("Could not start library worker: {error}")));
                });
                return;
            }
        };
        self.library_worker = Some(worker);
        if !self.send_library_command(LibraryCommand::Load, cx) {
            return;
        }
        let paths: Vec<_> = self
            .library_sources
            .visible()
            .into_iter()
            .filter(|source| source.enabled)
            .map(|source| source.path.clone())
            .collect();
        for path in paths {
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
                self.library.update(cx, |view, _| {
                    view.set_error(Some(message.into()));
                });
                false
            }
            None => {
                self.library.update(cx, |view, _| {
                    view.set_error(Some("Library worker is not running.".into()));
                });
                false
            }
        }
    }

    fn scan_library_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.send_library_command(LibraryCommand::Scan(path), cx) {
            self.library_scans_pending = self.library_scans_pending.saturating_add(1);
            self.library.update(cx, |view, _| {
                view.set_error(None);
                view.set_loading(true);
            });
        }
    }

    fn poll_library(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        loop {
            let event = match self.library_worker.as_ref().map(|worker| worker.try_recv()) {
                Some(Ok(event)) => event,
                Some(Err(TryRecvError::Empty)) | None => return,
                Some(Err(TryRecvError::Disconnected)) => {
                    self.library_worker = None;
                    self.library.update(cx, |view, _| {
                        view.set_loading(false);
                        view.set_error(Some("Library worker stopped.".into()));
                    });
                    return;
                }
            };
            self.apply_library_worker_event(event, window, cx);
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

    fn watch_entry(&self, entry: &LibraryEntry) -> WatchEntry {
        let title = entry
            .item
            .metadata
            .title
            .clone()
            .unwrap_or_else(|| entry_label(&entry.item.path));
        WatchEntry {
            key: entry.item.path.to_string_lossy().into_owned(),
            title,
            kind: entry.item.kind,
            artwork_hint: entry
                .poster
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            context: None,
            position: self
                .settings
                .resume_positions
                .get(&crate::probe::source_key(&entry.item.path))
                .copied()
                .unwrap_or(0.0),
            duration: None,
            speed: 1.0,
            completed: self
                .library_watched
                .get(&entry.item.path)
                .copied()
                .unwrap_or(entry.watched),
            last_played_at: entry.last_played_at.unwrap_or(0) as i64,
            plays: 0,
        }
    }

    fn apply_library_worker_event(
        &mut self,
        event: LibraryWorkerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let (Some(hwnd), Some(taskbar)) = (self.hwnd, self.taskbar.as_mut()) {
            taskbar.apply(hwnd, TaskbarState::from_scan_event(&event), Instant::now());
        }
        if matches!(
            event,
            LibraryWorkerEvent::Finished { .. }
                | LibraryWorkerEvent::EnrichFinished { .. }
                | LibraryWorkerEvent::Failed { .. }
                | LibraryWorkerEvent::Cancelled
        ) && !self.focus.is_focused(window)
        {
            if let (Some(hwnd), Some(taskbar)) = (self.hwnd, self.taskbar.as_mut()) {
                taskbar.flash_on_completion(hwnd, false, taskbar::MAX_FLASH_COUNT);
            }
        }
        match event {
            LibraryWorkerEvent::Started => self.library.update(cx, |view, _| {
                view.set_error(None);
                view.set_loading(true);
            }),
            LibraryWorkerEvent::Progress { found, indexed } => {
                self.library.update(cx, |view, _| {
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
                let watch = self.watch_entry(&entry);
                self.watch_entries
                    .retain(|current| current.key != watch.key);
                self.watch_entries.push(watch);
                let poster = entry.poster.clone();
                let item = self.library_browser_item(&entry);
                self.library.update(cx, |view, _| {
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
                let mut watch_entries = Vec::new();
                let items: Vec<_> = entries
                    .iter()
                    .filter(|entry| !self.library_hidden.contains(&entry.item.path))
                    .map(|entry| {
                        if let Some(poster) = &entry.poster {
                            artwork.insert(entry.item.path.clone(), poster.clone());
                        }
                        watch_entries.push(self.watch_entry(entry));
                        self.library_browser_item(entry)
                    })
                    .collect();
                self.watch_entries = watch_entries;
                self.library_scans_pending = 0;
                self.library.update(cx, |view, _| {
                    view.set_items(items);
                    view.set_artwork(artwork);
                    view.set_progress(None);
                    view.set_loading(false);
                    view.set_error(None);
                });
            }
            LibraryWorkerEvent::Finished { stats } => {
                self.library_scans_pending = 0;
                self.library.update(cx, |view, _| {
                    view.set_progress(None);
                    view.set_loading(false);
                });
                if stats.found == 0 {
                    self.notice = Some("Library folder has no media files.".into());
                }
            }
            LibraryWorkerEvent::Failed { message } => {
                self.library_scans_pending = 0;
                self.library.update(cx, |view, _| {
                    view.set_loading(false);
                    view.set_error(Some(message.clone()));
                });
            }
            LibraryWorkerEvent::Cancelled => {
                self.library_scans_pending = 0;
                self.library.update(cx, |view, _| {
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
        let events = self.library.update(cx, |view, _| view.events());
        for event in events {
            if let LibraryEvent::RefreshMetadata(paths) = &event {
                self.open_metadata_editor(paths.first().cloned(), cx);
                continue;
            }
            let watched = match &event {
                LibraryEvent::ToggleWatched(paths) => self
                    .library
                    .update(cx, |view, _| view.next_watched_state(paths)),
                _ => false,
            };
            let action = library_event_action(event, watched);
            self.apply_library_host_action(action, cx);
        }
    }

    // ---- library sources panel ----------------------------------------------

    fn source_host_id(&self, path: &Path) -> Option<i64> {
        self.library_sources
            .visible()
            .into_iter()
            .find(|source| source.path == path)
            .map(|source| source.id)
    }

    fn save_source_settings(&mut self) {
        let paths = persisted_source_paths(&self.library_sources);
        self.settings.library_folders = paths;
        self.settings_writer.submit(self.settings.clone());
    }

    fn source_view_path(&self, cx: &Context<Self>, id: i64) -> Option<PathBuf> {
        self.sources_view
            .read(cx)
            .sources()
            .get(id)
            .map(|source| source.path.clone())
    }

    fn drain_sources_events(&mut self, cx: &mut Context<Self>) {
        let events = self.sources_view.update(cx, |view, _| view.events());
        for event in events {
            match event {
                SourceEvent::Add { path } => {
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.to_string_lossy().into_owned());
                    if self
                        .library_sources
                        .add(SourceDraft {
                            path: path.clone(),
                            name,
                            ..SourceDraft::default()
                        })
                        .is_ok()
                    {
                        self.save_source_settings();
                        self.scan_library_path(path, cx);
                        self.notice = Some("Library source added; scan started".into());
                    }
                }
                SourceEvent::Edit { id, draft } => {
                    let Some(path) = self.source_view_path(cx, id) else {
                        continue;
                    };
                    let Some(host_id) = self.source_host_id(&path) else {
                        continue;
                    };
                    if self.library_sources.edit(host_id, draft).is_ok() {
                        self.save_source_settings();
                        self.notice = Some("Library source updated".into());
                    }
                }
                SourceEvent::Remove(id) => {
                    let Some(path) = self.source_view_path(cx, id) else {
                        continue;
                    };
                    let Some(host_id) = self.source_host_id(&path) else {
                        continue;
                    };
                    if self.library_sources.remove(host_id) {
                        self.save_source_settings();
                        self.notice = Some("Source hidden; indexed files were not deleted".into());
                    }
                }
                SourceEvent::SetEnabled { id, enabled } => {
                    let Some(path) = self.source_view_path(cx, id) else {
                        continue;
                    };
                    let Some(host_id) = self.source_host_id(&path) else {
                        continue;
                    };
                    if self.library_sources.set_enabled(host_id, enabled).is_ok() {
                        self.save_source_settings();
                        if enabled {
                            self.scan_library_path(path, cx);
                        }
                    }
                }
                SourceEvent::Scan(id) => {
                    if let Some(path) = self.source_view_path(cx, id) {
                        self.scan_library_path(path, cx);
                    }
                }
                SourceEvent::ScanAll => {
                    for path in persisted_source_paths(&self.library_sources) {
                        self.scan_library_path(path, cx);
                    }
                }
                SourceEvent::Browse => {
                    if let Some(path) = crate::file_dialogs::open_folder("Choose a library folder")
                    {
                        self.sources_view.update(cx, |view, cx| {
                            view.set_form_path(&path);
                            cx.notify();
                        });
                    }
                }
                SourceEvent::Close => self.show_sources = false,
            }
        }
    }

    // ---- metadata editor and provider configuration -------------------------

    fn selected_library_path(&self, cx: &Context<Self>) -> Option<PathBuf> {
        let view = self.library.read(cx);
        view.cursor()
            .and_then(|index| view.visible_rows().get(index))
            .and_then(|row| row.primary_path.clone())
    }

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
        self.metadata_path = Some(path);
        self.metadata_revision = 0;
        self.metadata_view.update(cx, |view, cx| {
            view.set_metadata(item.metadata, 0);
            view.set_candidates(Vec::new());
            cx.notify();
        });
        self.show_metadata = true;
        self.show_queue = false;
        cx.notify();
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
                                self.library.update(cx, |view, _| {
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
            view.refresh_presence(presence);
            cx.notify();
        });
    }

    fn save_provider_config(&mut self) {
        match serde_json::to_value(&self.provider_config) {
            Ok(value) => {
                self.settings.extras.insert("provider_config".into(), value);
                self.settings_writer.submit(self.settings.clone());
            }
            Err(error) => {
                self.error = Some(format!("Could not persist provider settings: {error}").into());
            }
        }
    }

    fn open_provider_config(&mut self, cx: &mut Context<Self>) {
        let config = self.provider_config.clone();
        self.provider_view.update(cx, |view, cx| {
            view.set_enabled(Provider::Tmdb, config.tmdb.enabled);
            view.set_enabled(Provider::Tvdb, config.tvdb.enabled);
            view.set_language(&config.tmdb.language);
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

    // ---- collections and smart playlists ------------------------------------

    fn library_browser_items(&self) -> Vec<BrowserItem> {
        self.watch_entries
            .iter()
            .filter_map(|entry| {
                let path = PathBuf::from(&entry.key);
                let item = library::local_item(&path).ok()?;
                let watched = self
                    .library_watched
                    .get(&path)
                    .copied()
                    .unwrap_or(entry.completed);
                Some(BrowserItem::new(
                    item,
                    watched,
                    (entry.last_played_at > 0).then_some(entry.last_played_at as u64),
                ))
            })
            .collect()
    }

    fn smart_library_items(&self) -> Vec<SmartItem> {
        self.watch_entries
            .iter()
            .filter_map(|entry| {
                let item = library::local_item(Path::new(&entry.key)).ok()?;
                Some(SmartItem::from_library(
                    &item,
                    WatchMetadata {
                        watched: self
                            .library_watched
                            .get(&PathBuf::from(&entry.key))
                            .copied()
                            .unwrap_or(entry.completed),
                        last_played: (entry.last_played_at > 0).then_some(entry.last_played_at),
                        ..WatchMetadata::default()
                    },
                ))
            })
            .collect()
    }

    fn save_collection_library(&mut self) {
        match serde_json::to_value(&self.collection_library) {
            Ok(value) => {
                self.settings.extras.insert("collections".into(), value);
                self.settings_writer.submit(self.settings.clone());
            }
            Err(error) => {
                self.error = Some(format!("Could not persist collections: {error}").into());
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
        self.feed_collections(cx);
        self.show_collections = true;
        self.show_queue = false;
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
                self.settings_writer.submit(self.settings.clone());
                self.notice = Some("Smart playlist saved".into());
            }
            Err(error) => {
                self.error = Some(format!("Could not persist smart playlist: {error}").into());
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
        self.smart_rules_view.update(cx, |view, cx| {
            view.set_definition(definition);
            cx.notify();
        });
        self.show_smart_rules = true;
        self.show_queue = false;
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
                        Ok(result) => self.smart_rules_view.update(cx, |view, cx| {
                            view.set_preview(Some(preview_counts(&result)));
                            cx.notify();
                        }),
                        Err(error) => self.error = Some(error.into()),
                    }
                }
                SmartRuleEvent::Close => self.show_smart_rules = false,
                SmartRuleEvent::AddRule(_)
                | SmartRuleEvent::RemoveRule(_)
                | SmartRuleEvent::UpdateRule { .. }
                | SmartRuleEvent::SetMatchMode(_)
                | SmartRuleEvent::SetSort { .. }
                | SmartRuleEvent::SetLimit(_) => {}
            }
        }
    }

    fn apply_library_host_action(&mut self, action: LibraryHostAction, cx: &mut Context<Self>) {
        match action {
            LibraryHostAction::Play(paths) => {
                if !paths.is_empty() {
                    self.start_queue(paths);
                    self.show_library = false;
                    self.show_queue = false;
                }
            }
            LibraryHostAction::Scan(path) => self.scan_library_path(path, cx),
            LibraryHostAction::ScanAll => {
                let paths: Vec<_> = self
                    .library_sources
                    .visible()
                    .into_iter()
                    .filter(|source| source.enabled)
                    .map(|source| source.path.clone())
                    .collect();
                for path in paths {
                    self.scan_library_path(path, cx);
                }
            }
            LibraryHostAction::Cancel => {
                if self.send_library_command(LibraryCommand::Cancel, cx) {
                    self.library_scans_pending = 0;
                    self.library.update(cx, |view, _| {
                        view.set_loading(false);
                        view.set_progress(None);
                    });
                    self.notice = Some("Library scan cancelled".into());
                }
            }
            LibraryHostAction::SetWatched(paths, watched) => {
                for path in &paths {
                    self.library_watched.insert(path.clone(), watched);
                }
                self.library.update(cx, |view, _| {
                    view.set_watched(&paths, watched);
                });
                self.notice = Some("Watch state changed for this session only.".into());
            }
            LibraryHostAction::Reveal(path) => {
                if let Err(error) = crate::win32::reveal_parent(&path) {
                    self.notice = Some(error.into());
                }
            }
            LibraryHostAction::Hide(paths) => {
                if paths.is_empty() {
                    return;
                }
                self.library_hidden.extend(paths.iter().cloned());
                self.library.update(cx, |view, _| view.remove_paths(&paths));
                self.notice = Some("Hidden from the library view; files were not deleted.".into());
            }
            LibraryHostAction::ManageSources => {
                self.show_sources = true;
                self.show_queue = false;
                self.show_library = true;
                self.close_menus();
            }
            LibraryHostAction::Close => {
                self.show_library = false;
                self.show_queue = false;
            }
            LibraryHostAction::Unavailable(reason) => {
                self.notice = Some(reason.into());
            }
        }
        cx.notify();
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
        let path = self.playlist[index].clone();
        let key = crate::probe::source_key(&path);
        let position = if self.settings.remember_position
            && !crate::probe::classify_source(&path).is_remote()
        {
            self.settings
                .resume_positions
                .get(&key)
                .copied()
                .unwrap_or(0.0)
        } else {
            0.0
        };
        crate::diag::info(format_args!(
            "resume session prompt shown at {:.1}s",
            position
        ));
        self.resume_prompt = Some(ResumePrompt {
            position,
            session: true,
            title: entry_label(&path),
        });
    }

    fn open_playlist_item(&mut self, index: usize) {
        // Save the outgoing item before the index or playlist changes;
        // `remember_current` keys positions by the playlist entry.
        self.remember_current();
        self.cancel_pending_opens();
        self.play_playlist_item(index);
    }

    /// Replace the queue with already-resolved entries and open the first one.
    fn start_queue(&mut self, paths: Vec<PathBuf>) {
        self.cancel_pending_opens();
        let generation = self.open_generation;
        let (tx, rx) = std::sync::mpsc::channel();
        self.queue_rx = Some(rx);
        std::thread::spawn(move || {
            let resolved = resolve_queue_paths(paths);
            let _ = tx.send(QueueResolveResult {
                generation,
                paths: resolved,
            });
        });
    }

    /// Drain the Win32 bridge without holding an immutable borrow of `self`
    /// while dispatching actions that need `&mut self`.
    fn drain_shell_messages(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut messages = Vec::new();
        if let Some(bridge) = &self.message_bridge {
            bridge.clear_pending();
            while let Ok(message) = bridge.receiver().try_recv() {
                messages.push(message);
            }
        }
        for message in messages {
            if let Some(route) = route_shell_message(message) {
                self.apply_shell_route(route, window, cx);
            }
        }
    }

    /// Suppress the second delivery when both GPUI and WM_DROPFILES report
    /// the same Explorer drop within a short window.
    fn note_drop(&mut self, paths: Vec<PathBuf>) -> Option<Vec<PathBuf>> {
        let now = Instant::now();
        let fresh = fresh_drop(self.last_drop.clone(), paths.clone(), now);
        if fresh.is_some() {
            self.last_drop = Some((paths, now));
        }
        fresh
    }

    fn apply_shell_route(
        &mut self,
        route: ShellRoute,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match route {
            ShellRoute::OpenRequests(requests) => {
                self.start_queue(open_requests_to_paths(&requests))
            }
            ShellRoute::OpenPaths(paths) => {
                if let Some(paths) = self.note_drop(paths) {
                    self.start_queue(paths);
                }
            }
            ShellRoute::Media(action) => self.dispatch_media_action(action, window, cx),
        }
        cx.notify();
    }

    fn dispatch_media_action(
        &mut self,
        action: MediaAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let command = match action {
            MediaAction::Hotkey(id) => MediaCommand::from_hotkey_id(id),
            MediaAction::PlayPause | MediaAction::Play | MediaAction::Pause => {
                Some(MediaCommand::PlayPause)
            }
            MediaAction::Stop => Some(MediaCommand::Stop),
            MediaAction::Next => Some(MediaCommand::Next),
            MediaAction::Previous => Some(MediaCommand::Previous),
            MediaAction::VolumeUp => Some(MediaCommand::VolumeUp),
            MediaAction::VolumeDown => Some(MediaCommand::VolumeDown),
            MediaAction::Mute => Some(MediaCommand::Mute),
        };
        let Some(command) = command else {
            return;
        };
        // Held keys repeat; toggles/discrete skips must fire once per press.
        let now = Instant::now();
        let is_repeat = is_repeat_action(self.last_media_action, action, now);
        let gate = repeat_policy(action, is_repeat);
        if matches!(action, MediaAction::Hotkey(_)) {
            // OS non-repeat flags already handle discrete hotkeys.
            self.last_media_action = None;
        } else {
            self.last_media_action = Some((action, now));
        }
        if !command.should_dispatch(gate) {
            return;
        }
        match command {
            MediaCommand::PlayPause => match action {
                MediaAction::Play if !self.paused => {}
                MediaAction::Pause if self.paused => {}
                _ => self.toggle_play(cx),
            },
            MediaCommand::Stop => self.stop_playback(cx),
            MediaCommand::Next => self.next_media(cx),
            MediaCommand::Previous => self.prev_media(cx),
            MediaCommand::SeekForward => self.seek_by(5.0, cx),
            MediaCommand::SeekBack => self.seek_by(-5.0, cx),
            MediaCommand::VolumeUp => self.set_volume(0.05, cx),
            MediaCommand::VolumeDown => self.set_volume(-0.05, cx),
            MediaCommand::Mute => self.toggle_mute(cx),
            MediaCommand::Fullscreen => window.toggle_fullscreen(),
        }
    }

    fn stop_playback(&mut self, cx: &mut Context<Self>) {
        self.cancel_pending_opens();
        self.remember_current();
        self.close_playback();
        self.paused = true;
        cx.notify();
    }

    /// Invalidate every in-flight open. The generation makes it impossible for
    /// a worker result to reopen media after a queue replacement or Stop.
    fn cancel_pending_opens(&mut self) {
        self.open_generation = self.open_generation.wrapping_add(1);
        self.network_rx = None;
        self.network_status = None;
        self.queue_rx = None;
        self.torrent_rx = None;
        self.torrent_status = None;
        self.pending_open = None;
        self.magnet_fetch = None;
        self.magnet_torrent = None;
        self.magnet_session.cancel();
        self.show_magnet = false;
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
        self.start_queue(vec![path.to_owned()]);
    }

    fn open_media(&mut self, path: &Path) {
        self.open_media_titled(path, entry_label(path));
    }

    fn open_media_titled(&mut self, path: &Path, title: String) {
        self.close_playback();
        self.pending_resume = None;
        self.resume_prompt = None;
        let auto_resume = self.resume_autoplay.take();
        let key = self
            .playlist
            .get(self.playlist_index)
            .map(|p| crate::probe::source_key(p))
            .unwrap_or_else(|| crate::probe::source_key(path));
        let speed = self
            .settings
            .resume_speeds
            .get(&key)
            .copied()
            .unwrap_or(self.settings.speed)
            .clamp(0.05, 16.0);
        self.settings.speed = speed;
        let saved_pos = if self.settings.remember_position
            && !crate::probe::classify_source(path).is_remote()
        {
            self.settings.resume_positions.get(&key).copied()
        } else {
            None
        };
        let start_at = if playback::is_http_url(path) {
            // Remote probing can take up to 15 s; the worker applies the
            // duration guard once the metadata is available.
            saved_pos.filter(|pos| *pos > 5.0)
        } else {
            saved_pos.filter(|pos| {
                *pos > 5.0 && {
                    let duration = playback::probe_duration(path);
                    duration <= 0.0 || *pos < duration - 5.0
                }
            })
        };
        // Manual opens pause at the first frame and ask. A session accepted
        // from the startup prompt carries its own start position.
        self.pending_resume = if auto_resume.is_some() {
            None
        } else {
            start_at
        };
        if playback::is_http_url(path) {
            self.start_network_open(path, title, auto_resume, speed);
            return;
        }

        let resolved = playback::resolve_backend(&self.settings);
        if self.settings.backend == BackendKind::Auto
            && !self.fallback_asked
            && matches!(resolved, Ok(Resolved::Native))
        {
            self.ask_fallback(
                path,
                title,
                auto_resume.unwrap_or(0.0),
                "mpv.exe was not found",
            );
            return;
        }
        let overlay = match &resolved {
            Ok(Resolved::Mpv(_)) => match self.ensure_overlay() {
                Ok(hwnd) => Some(hwnd),
                Err(_) => {
                    // The window is not ready yet (first render). Keep the
                    // request and open it as soon as the HWND exists.
                    self.pending_open = Some(PendingOpen {
                        path: path.to_owned(),
                        title,
                    });
                    return;
                }
            },
            // Native playback ignores the embed handle; pass the main window so
            // display detection reads the monitor the player is actually on.
            _ => self.hwnd,
        };
        let generation = self.open_generation;
        let settings = self.settings.clone();
        let overlay_raw = overlay.map(|handle| handle.0 as isize);
        let source = path.to_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        self.network_rx = Some(rx);
        self.network_status = Some("Opening media...".into());
        std::thread::spawn(move || {
            let overlay = overlay_raw.map(|value| HWND(value as *mut core::ffi::c_void));
            let result = Playback::open(&source, &settings, overlay, auto_resume);
            let _ = tx.send(NetworkOpenResult {
                generation,
                path: source,
                title,
                result,
            });
        });
    }

    /// Probe and start a remote source off the UI thread. The HWND for the
    /// mpv overlay is created here on the UI thread and only borrowed by the
    /// worker as a raw handle value.
    fn start_network_open(
        &mut self,
        path: &Path,
        title: String,
        start_at: Option<f64>,
        speed: f32,
    ) {
        let resolved = playback::resolve_backend(&self.settings);
        if self.settings.backend == BackendKind::Auto
            && !self.fallback_asked
            && matches!(resolved, Ok(Resolved::Native))
        {
            self.ask_fallback(
                path,
                title,
                start_at.unwrap_or(0.0),
                "mpv.exe was not found",
            );
            return;
        }
        let overlay = match &resolved {
            Ok(Resolved::Mpv(_)) => match self.ensure_overlay() {
                Ok(hwnd) => Some(hwnd),
                Err(_) => {
                    self.pending_open = Some(PendingOpen {
                        path: path.to_owned(),
                        title,
                    });
                    return;
                }
            },
            _ => None,
        };
        let generation = self.open_generation;
        let settings = self.settings.clone();
        // HWND is not Send; carry the handle value across the thread boundary.
        let overlay_raw = overlay.map(|handle| handle.0 as isize);
        let source = path.to_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        self.network_rx = Some(rx);
        self.network_status = Some("Opening remote stream...".into());
        std::thread::spawn(move || {
            // One probe supplies both the resume guard and mpv's metadata
            // override, so the worker never probes the URL twice.
            let info = crate::probe::probe(&source);
            let at = start_at.filter(|pos| info.duration <= 0.0 || *pos < info.duration - 5.0);
            let mut worker_settings = settings;
            worker_settings.speed = speed;
            let overlay = overlay_raw.map(|value| HWND(value as *mut core::ffi::c_void));
            let result = Playback::open_with_headers_and_args(
                &source,
                &worker_settings,
                overlay,
                at,
                Vec::new(),
                Vec::new(),
                Some(info),
            );
            let _ = tx.send(NetworkOpenResult {
                generation,
                path: source,
                title,
                result,
            });
        });
    }

    fn poll_queue(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let received = self.queue_rx.as_ref().map(|rx| rx.try_recv());
        match received {
            Some(Ok(result)) => {
                self.queue_rx = None;
                if result.generation != self.open_generation {
                    return;
                }
                if result.paths.is_empty() {
                    self.restore_session();
                    return;
                }
                self.playlist = result.paths;
                self.playlist_index = 0;
                self.open_playlist_item(0);
                cx.notify();
            }
            Some(Err(TryRecvError::Empty)) => window.request_animation_frame(),
            Some(Err(TryRecvError::Disconnected)) | None => {
                if matches!(received, Some(Err(TryRecvError::Disconnected))) {
                    self.queue_rx = None;
                }
            }
        }
    }

    fn poll_network(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let received = self.network_rx.as_ref().map(|rx| rx.try_recv());
        match received {
            Some(Ok(result)) => {
                self.network_rx = None;
                self.network_status = None;
                if result.generation != self.open_generation {
                    return;
                }
                match result.result {
                    Ok(playback) => {
                        // Only the queue entry this worker was started for may
                        // be replaced by the finished playback.
                        if self.playlist.get(self.playlist_index) == Some(&result.path) {
                            self.finish_open(playback, &result.path, result.title);
                            self.remember_current();
                        }
                    }
                    Err(err) => self.error = Some(err.into()),
                }
                cx.notify();
            }
            Some(Err(TryRecvError::Empty)) => window.request_animation_frame(),
            Some(Err(TryRecvError::Disconnected)) => {
                self.network_rx = None;
                self.network_status = None;
                self.error = Some("remote open worker stopped".into());
            }
            None => {}
        }
    }

    /// Native reopen used by the one-time fallback and by no-mpv launches.
    fn open_native_at(&mut self, path: &Path, title: String, start_at: f64) {
        self.close_playback();
        match Playback::open_native_at(path, &self.settings, self.hwnd, Some(start_at)) {
            Ok(playback) => self.finish_open(playback, path, title),
            Err(err) => self.error = Some(err.into()),
        }
    }

    fn finish_open(&mut self, playback: Playback, path: &Path, title: String) {
        let mut playback = playback;
        let resume = self.pending_resume.take();
        if resume.is_some() {
            playback.set_paused(true);
            self.paused = true;
        } else {
            self.paused = false;
        }
        self.native_subtitles.open_media(path);
        self.subtitles = if playback::local_subtitles_supported(path) && self.settings.subtitles {
            subs::load_for(path)
        } else {
            None
        };
        self.queue_ass(if self.settings.subtitles {
            ui_ass::document_for_media(path)
        } else {
            None
        });
        self.title = title.into();
        self.resume_prompt = resume.map(|position| ResumePrompt {
            position,
            session: false,
            title: self.title.to_string(),
        });
        if let Some(prompt) = &self.resume_prompt {
            crate::diag::info(format_args!(
                "resume prompt shown at {:.1}s",
                prompt.position
            ));
        }
        self.error = None;
        self.last_mpv_sync = Instant::now();
        self.playing_source = Some(path.to_owned());
        self.playback = Some(playback);
        if let Some(mpv) = self.playback.as_ref().and_then(Playback::mpv) {
            mpv.sync_state();
        }
    }

    fn close_playback(&mut self) {
        self.playback = None;
        self.playing_source = None;
        self.retired_image = self.image.take();
        self.video_size = None;
        self.frame_pump.reset();
        self.subtitles = None;
        self.resume_prompt = None;
        let generation = self.native_subtitles.generation();
        let _ = self.native_subtitles.clear(generation);
        self.queue_ass(None);
        self.seek_preview = None;
        self.ab_loop_a = None;
        self.ab_loop_b = None;
        if let Some(overlay) = self.overlay {
            crate::win32::hide_video_overlay(overlay);
        }
    }

    fn ensure_overlay(&mut self) -> Result<HWND, String> {
        if let Some(hwnd) = self.overlay {
            return Ok(hwnd);
        }
        let owner = self
            .hwnd
            .or_else(crate::win32::find_main_window)
            .ok_or("player window is not ready for the video overlay")?;
        self.hwnd = Some(owner);
        let overlay = crate::win32::create_video_overlay(owner)
            .ok_or("could not create the video overlay window")?;
        // CreateWindowExW starts it visible at 0,0; the render loop places it.
        crate::win32::hide_video_overlay(overlay);
        self.overlay = Some(overlay);
        Ok(overlay)
    }

    fn ask_fallback(&mut self, path: &Path, title: String, start_at: f64, reason: &str) {
        if self.fallback_asked {
            self.error = Some(reason.to_owned().into());
            return;
        }
        self.close_playback();
        self.fallback_asked = true;
        self.fallback_prompt = Some(FallbackRequest {
            path: path.to_owned(),
            title,
            start_at,
            reason: reason.to_owned(),
        });
    }

    fn resolve_fallback(&mut self, accept: bool) {
        let Some(request) = self.fallback_prompt.take() else {
            return;
        };
        if !accept {
            self.error = Some(format!("{}; native playback was not used", request.reason).into());
            return;
        }
        // Persist the choice: the prompt is deliberately asked only once.
        self.settings.backend = BackendKind::Native;
        self.settings_writer.submit(self.settings.clone());
        self.open_native_at(&request.path, request.title, request.start_at);
        self.notice = Some(
            format!(
                "mpv unavailable ({}); reopened at {} with the native engine",
                request.reason,
                fmt_time(request.start_at)
            )
            .into(),
        );
    }

    fn open_file(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = crate::file_dialogs::open_file(
            "Open media",
            &[("Media and playlists", player::MEDIA_EXTS)],
        ) {
            self.open_requested(&path);
            cx.notify();
        }
    }

    fn resume_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let prompt = self.resume_prompt.as_ref();
        let at = prompt.map(|prompt| prompt.position).unwrap_or(0.0);
        let session = prompt.is_some_and(|prompt| prompt.session);
        let title = prompt
            .map(|prompt| prompt.title.clone())
            .unwrap_or_default();
        let heading = if session {
            "Resume last playback?"
        } else {
            "Resume playback?"
        };
        let body = if session {
            format!("Continue {title}?")
        } else {
            format!("{title} has a saved position.")
        };
        let decline = if session { "Start fresh" } else { "Start over" };
        let accept = if session {
            "Resume".to_owned()
        } else {
            format!("Resume from {}", crate::player::format_time(at))
        };
        centered_modal(
            div()
                .size_full()
                .flex()
                .flex_col()
                .justify_center()
                .gap(px(12.0))
                .p(px(22.0))
                .child(
                    div()
                        .text_size(px(18.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(heading),
                )
                .child(div().text_size(px(12.0)).text_color(rgb(MUTED)).child(body))
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(rgb(MUTED))
                        .child("Enter  resume  ·  Esc  start over"),
                )
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(8.0))
                        .child(
                            div()
                                .id("resume-start-over")
                                .px(px(14.0))
                                .py(px(7.0))
                                .rounded_md()
                                .bg(rgb(0x2a2a2a))
                                .cursor_pointer()
                                .hover(|style| style.bg(rgb(0x343434)))
                                .child(decline)
                                .on_click(
                                    cx.listener(|this, _: &ClickEvent, _, cx| this.start_over(cx)),
                                ),
                        )
                        .child(
                            div()
                                .id("resume-continue")
                                .px(px(14.0))
                                .py(px(7.0))
                                .rounded_md()
                                .bg(rgb(ACCENT))
                                .text_color(rgb(0x141414))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .cursor_pointer()
                                .hover(|style| style.opacity(0.9))
                                .child(accept)
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.resume_from_saved(cx)
                                })),
                        ),
                ),
            540.0,
            0.30,
        )
    }

    fn open_source_dialog(&mut self, cx: &mut Context<Self>) {
        self.open_dialog_view = cx.new(|_| OpenDialogView::new());
        // Keep the common case one Enter away, but the field is editable.
        if let Some(text) = crate::win32::clipboard_text() {
            let text = text.trim();
            if text.starts_with("magnet:") {
                self.open_dialog_view
                    .update(cx, |view, _| view.set_source_text(text));
            }
        }
        self.show_open_dialog = true;
        cx.notify();
    }

    fn open_magnet(&mut self, magnet: String, cx: &mut Context<Self>) {
        let magnet = crate::url_prompt::normalize_magnet(&magnet);
        if let Err(error) = crate::url_prompt::PromptSource::parse(&magnet) {
            self.error = Some(error.into());
            cx.notify();
            return;
        }
        self.cancel_pending_opens();
        self.remember_current();
        self.playlist = vec![PathBuf::from(&magnet)];
        self.playlist_index = 0;
        self.start_magnet(magnet);
        cx.notify();
    }

    fn resume_from_saved(&mut self, cx: &mut Context<Self>) {
        if let Some(prompt) = self.resume_prompt.take() {
            crate::diag::info(format_args!("resume accepted at {:.1}s", prompt.position));
            if prompt.session {
                self.resume_autoplay = Some(prompt.position);
                let index = self.playlist_index;
                self.play_playlist_item(index);
            } else {
                if let Some(playback) = self.playback.as_mut() {
                    playback.seek(prompt.position);
                    playback.set_paused(false);
                }
                self.paused = false;
            }
        }
        cx.notify();
    }

    fn start_over(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.resume_prompt.take() else {
            return;
        };
        crate::diag::info("resume declined; starting over");
        if prompt.session {
            self.playlist.clear();
            self.playlist_index = 0;
            self.settings.last_playlist.clear();
            self.settings.last_playlist_index = 0;
            self.settings_writer.submit(self.settings.clone());
            cx.notify();
            return;
        }
        if let Some(path) = self.playing_source.clone() {
            let key = crate::probe::source_key(&path);
            if self.settings.resume_positions.remove(&key).is_some() {
                self.settings_writer.submit(self.settings.clone());
            }
        }
        if let Some(playback) = self.playback.as_mut() {
            playback.seek(0.0);
            playback.set_paused(false);
        }
        self.paused = false;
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
                        self.open_magnet(value, cx);
                    } else {
                        self.open_requested(Path::new(&value));
                    }
                }
                OpenDialogEvent::Validate(ValidationRequest::Quality(request)) => {
                    self.show_open_dialog = false;
                    let url = request.source().as_str().to_owned();
                    self.open_requested(Path::new(&url));
                }
                OpenDialogEvent::Validate(ValidationRequest::Source(_)) => {
                    self.show_open_dialog = false;
                    self.notice =
                        Some("Network source validation is not connected in this build.".into());
                }
                OpenDialogEvent::Cancel => self.show_open_dialog = false,
                OpenDialogEvent::FetchUpnpDescription(_)
                | OpenDialogEvent::Authenticate { .. }
                | OpenDialogEvent::AddRecent(_) => {}
            }
        }
    }

    /// Metadata resolution runs on a worker; the user then chooses which files
    /// to play or queue from the in-player magnet panel.
    fn start_magnet(&mut self, magnet: String) {
        let magnet = crate::url_prompt::normalize_magnet(&magnet);
        // Stop the outgoing media before the queue entry becomes the magnet.
        // Otherwise periodic position saves would key the old playback
        // position under the new magnet.
        self.close_playback();
        self.paused = false;
        self.error = None;
        self.magnet_torrent = None;
        self.magnet_fetch = None;
        self.magnet_session = MagnetSession::new(MagnetConfig::default());
        if let Err(err) = self.magnet_session.paste(&magnet) {
            self.error = Some(err.into());
            return;
        }
        self.show_magnet = true;
        self.start_magnet_fetch();
    }

    /// Start (or retry) metadata resolution for the session's parked magnet.
    fn start_magnet_fetch(&mut self) {
        self.magnet_torrent = None;
        let fetch = match self.magnet_session.begin_fetch() {
            Ok(fetch) => fetch,
            Err(err) => {
                self.error = Some(err.into());
                return;
            }
        };
        self.magnet_fetch = Some(fetch.id());
        let magnet = fetch.magnet().to_owned();
        self.torrent_status = Some("Fetching torrent metadata...".into());
        if self.torrent_server.is_none() {
            match TorrentServer::start() {
                Ok(server) => self.torrent_server = Some(server),
                Err(err) => {
                    crate::diag::error(format_args!("magnet unavailable: {err}"));
                    self.torrent_status = None;
                    if let Some(id) = self.magnet_fetch.take() {
                        self.magnet_session.fetch_failed(id, &err);
                    }
                    self.error = Some(err.into());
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
            let _ = tx.send(TorrentOpenResult {
                generation,
                result: torrent::resolve_magnet(port, &magnet),
            });
        });
    }

    /// Copy the headless session into the presentation panel.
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

    /// Apply panel intents to the session. Runs every frame because clicks and
    /// keys both queue events inside the view.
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
                        Err(err) => self.error = Some(err.into()),
                    }
                }
                MagnetEvent::Cancel | MagnetEvent::Close => {
                    self.magnet_session.cancel();
                    self.magnet_fetch = None;
                    self.magnet_torrent = None;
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
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    self.notice = Some("Magnet diagnostics copied".into());
                }
            }
        }
        if self.show_magnet {
            self.sync_magnet_view(cx);
        }
    }

    /// The first chosen file plays; the rest join the queue as stream entries.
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
        crate::diag::info(format_args!(
            "magnet playback starting: {} of {} selected file(s) queued",
            first.to_string_lossy(),
            self.playlist.len()
        ));
        self.open_media_titled(&first, request.title);
    }

    fn poll_torrent(&mut self, window: &mut Window) {
        let received = self.torrent_rx.as_ref().map(|rx| rx.try_recv());
        match received {
            Some(Ok(result)) => {
                self.torrent_rx = None;
                if result.generation != self.open_generation {
                    return; // queue changed or playback was stopped meanwhile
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
                            crate::diag::info(format_args!(
                                "magnet metadata ready: {} file(s), torrent {}",
                                resolved.files.len(),
                                resolved.id
                            ));
                            self.magnet_torrent = Some(resolved);
                        }
                    }
                    Err(err) => {
                        self.torrent_status = None;
                        self.magnet_session.fetch_failed(id, &err);
                        crate::diag::error(format_args!("magnet failed: {err}"));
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

    fn remember_current(&mut self) {
        if let Some(playback) = &self.playback {
            if let Some(path) = self.playlist.get(self.playlist_index) {
                let key = crate::probe::source_key(path);
                let remote = crate::probe::classify_source(path).is_remote();
                let pos = playback.position();
                let duration = playback.duration();
                if self.settings.remember_position
                    && self.resume_prompt.is_none()
                    && !remote
                    && pos > 5.0
                    && (duration <= 0.0 || pos < duration - 5.0)
                {
                    self.settings.resume_positions.insert(key.clone(), pos);
                } else if !remote && pos > 0.0 && duration > 0.0 && pos >= duration - 5.0 {
                    self.settings.resume_positions.remove(&key);
                }
                self.settings.resume_speeds.insert(key, playback.speed());
            }
        }
        if self.settings.remember_position {
            let (playlist, index) = persisted_playlist(&self.playlist, self.playlist_index);
            self.settings.last_playlist = playlist;
            self.settings.last_playlist_index = index;
        }
        self.settings_writer.submit(self.settings.clone());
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
            if let Some(playback) = &mut self.playback {
                playback.set_paused(true);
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
                .playback
                .as_ref()
                .map(Playback::eof_reached)
                .unwrap_or(false);
        if resuming_at_end {
            if let Some(playback) = &mut self.playback {
                playback.seek(0.0);
            }
            self.paused = false;
        } else {
            self.paused = !self.paused;
        }
        if let Some(playback) = &mut self.playback {
            playback.set_paused(self.paused);
        }
        self.remember_current();
        cx.notify();
    }

    fn seek_by(&mut self, delta: f64, cx: &mut Context<Self>) {
        let at = self
            .playback
            .as_ref()
            .map(|p| p.position() + delta)
            .unwrap_or(0.0);
        self.seek_absolute(at, cx);
    }

    fn seek_fraction(&mut self, fraction: f64, cx: &mut Context<Self>) {
        let at = fraction.clamp(0.0, 1.0) * self.playback_duration();
        self.seek_absolute(at, cx);
    }

    fn seek_absolute(&mut self, at: f64, cx: &mut Context<Self>) {
        let duration = self.playback_duration();
        if let Some(playback) = &mut self.playback {
            playback.seek(at.clamp(0.0, duration));
            cx.notify();
        }
    }

    fn playback_duration(&self) -> f64 {
        self.playback
            .as_ref()
            .map(Playback::duration)
            .unwrap_or(0.0)
    }

    fn start_window_drag(
        &mut self,
        _: &MouseDownEvent,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        window.start_window_move();
    }

    fn seek_click(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.seek_drag = true;
        if self.playback_duration() <= 0.0 {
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
            self.settings_writer.submit(self.settings.clone());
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
            if let Some(playback) = &mut self.playback {
                playback.set_muted(false);
            }
        }
        if let Some(playback) = &mut self.playback {
            playback.set_volume(volume);
        }
        cx.notify();
    }

    fn set_volume(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.settings.volume = (self.settings.volume + delta).clamp(0.0, 1.0);
        if let Some(playback) = &mut self.playback {
            playback.set_volume(self.settings.volume);
        }
        self.settings_writer.submit(self.settings.clone());
        cx.notify();
    }

    fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        self.settings.muted = !self.settings.muted;
        if let Some(playback) = &mut self.playback {
            playback.set_muted(self.settings.muted);
        }
        self.settings_writer.submit(self.settings.clone());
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

    fn toggle_queue(&mut self, cx: &mut Context<Self>) {
        self.show_queue = !self.show_queue;
        if self.show_queue {
            self.feed_playlist(cx);
        }
    }

    /// Overlays own their keys in close-first order. `true` means the key was
    /// consumed and must not reach the global playback bindings.
    fn handle_overlay_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = &event.keystroke;
        if self.resume_prompt.is_some() {
            let k = key.key.as_str();
            if k.eq_ignore_ascii_case("enter") || k.eq_ignore_ascii_case("r") {
                self.resume_from_saved(cx);
            } else if k.eq_ignore_ascii_case("escape") || k.eq_ignore_ascii_case("s") {
                self.start_over(cx);
            }
            return true;
        }
        if self.show_open_dialog {
            let _ = self
                .open_dialog_view
                .update(cx, |view, _| view.handle_key(key));
            self.drain_open_dialog_events(cx);
            return true;
        }
        if self.show_magnet {
            let _ = self.magnet_view.update(cx, |view, _| view.handle_key(key));
            self.drain_magnet_events(cx);
            return true;
        }
        if self.fallback_prompt.is_some() {
            let k = key.key.as_str();
            if k.eq_ignore_ascii_case("enter") {
                self.resolve_fallback(true);
            } else if k.eq_ignore_ascii_case("escape") {
                self.resolve_fallback(false);
            }
            return true;
        }
        if self.show_help || self.show_media_info {
            let k = key.key.as_str();
            if k.eq_ignore_ascii_case("escape") {
                self.show_help = false;
                self.show_media_info = false;
            }
            return true;
        }
        if self.palette.read(cx).is_open() {
            let _ = self.palette.update(cx, |view, _| view.handle_key(key));
            self.drain_palette_events(window, cx);
            return true;
        }
        if self.show_track_menu {
            let _ = self.track_menu.update(cx, |view, _| view.handle_key(key));
            self.drain_track_events(cx);
            return true;
        }
        if self.show_error_dialog {
            let _ = self.error_dialog.update(cx, |view, _| view.handle_key(key));
            self.drain_error_dialog_events(window, cx);
            return true;
        }
        if self.show_media_tools {
            let _ = self.media_tools.update(cx, |view, _| view.handle_key(key));
            self.drain_media_tools_events(cx);
            return true;
        }
        if self.show_about {
            let _ = self.about.update(cx, |view, _| view.handle_key(key));
            self.drain_about_events(cx);
            return true;
        }
        if self.show_auth {
            let _ = self.auth_view.update(cx, |view, _| view.handle_key(key));
            self.drain_auth_events(cx);
            return true;
        }
        if self.show_first_run {
            let _ = self
                .first_run_view
                .update(cx, |view, _| view.handle_key(key));
            self.drain_first_run_events(cx);
            return true;
        }
        if self.show_update_banner {
            let _ = self
                .update_banner_view
                .update(cx, |view, _| view.handle_key(key));
            self.drain_update_banner_events(cx);
            return true;
        }
        if self.show_settings {
            let _ = self
                .settings_view
                .update(cx, |view, _| view.handle_key(key));
            self.drain_settings_events(cx);
            return true;
        }
        if self.show_continue {
            let _ = self
                .continue_watching
                .update(cx, |view, _| view.handle_key(key));
            self.drain_continue_events(cx);
            return true;
        }
        if self.show_sources {
            let _ = self.sources_view.update(cx, |view, _| view.handle_key(key));
            self.drain_sources_events(cx);
            return true;
        }
        if self.show_metadata {
            let _ = self
                .metadata_view
                .update(cx, |view, _| view.handle_key(key));
            self.drain_metadata_events(cx);
            return true;
        }
        if self.show_providers {
            let _ = self
                .provider_view
                .update(cx, |view, _| view.handle_key(key));
            self.drain_provider_events(cx);
            return true;
        }
        if self.show_collections {
            let _ = self
                .collections_view
                .update(cx, |view, _| view.handle_key(key));
            self.drain_collections_events(cx);
            return true;
        }
        if self.show_smart_rules {
            let _ = self
                .smart_rules_view
                .update(cx, |view, _| view.handle_key(key));
            self.drain_smart_rule_events(cx);
            return true;
        }
        if self.show_bookmarks {
            let _ = self
                .bookmarks_view
                .update(cx, |view, _| view.handle_key(key));
            self.drain_bookmarks_events(cx);
            return true;
        }
        if self.show_subtitle_sync {
            let _ = self
                .subtitle_sync_view
                .update(cx, |view, _| view.handle_key(key));
            self.drain_subtitle_sync_events(cx);
            return true;
        }
        if self.show_subtitle_search {
            let _ = self
                .subtitle_search_view
                .update(cx, |view, _| view.handle_key(key));
            self.drain_subtitle_search_events(cx);
            return true;
        }
        if self.show_smb_browser {
            let _ = self
                .smb_browser_view
                .update(cx, |view, _| view.handle_key(key));
            self.drain_smb_browser_events(cx);
            return true;
        }
        if self.show_upnp_browser {
            let _ = self
                .upnp_browser_view
                .update(cx, |view, _| view.handle_key(key));
            self.drain_upnp_browser_events(cx);
            return true;
        }
        if self.show_playlist_save {
            let _ = self
                .playlist_save_view
                .update(cx, |view, _| view.handle_key(key));
            self.drain_playlist_save_events(cx);
            return true;
        }
        if self.show_health {
            let _ = self.health_view.update(cx, |view, _| view.handle_key(key));
            self.drain_health_events(cx);
            return true;
        }
        if self.show_keybindings {
            let _ = self
                .keybindings_view
                .update(cx, |view, _| view.handle_key(key));
            self.drain_keybindings_events(cx);
            return true;
        }
        if self.show_mini {
            let _ = self.mini_view.update(cx, |view, _| view.handle_key(key));
            self.drain_mini_events(cx);
            return true;
        }
        false
    }

    fn handle_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        if self.handle_overlay_key(event, window, cx) {
            cx.notify();
            return;
        }
        if key.eq_ignore_ascii_case("p")
            && event.keystroke.modifiers.control
            && event.keystroke.modifiers.shift
        {
            self.open_palette(cx);
            cx.notify();
            return;
        }
        if self.show_queue {
            let consumed = self
                .playlist_view
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_playlist_events(cx);
            if consumed {
                cx.notify();
                return;
            }
        }
        if self.show_library {
            let consumed = self
                .library
                .update(cx, |view, _| view.handle_key(&event.keystroke));
            self.drain_library_view_events(cx);
            if consumed {
                cx.notify();
                return;
            }
        }
        let modifiers = crate::keymap::Modifiers::new(
            event.keystroke.modifiers.control,
            event.keystroke.modifiers.alt,
            event.keystroke.modifiers.shift,
        );
        if let Some(action) = self.settings.keymap().action_for(key, modifiers) {
            self.dispatch_action(action, window, cx);
            cx.notify();
            return;
        }
        if key.eq_ignore_ascii_case("p") && event.keystroke.modifiers.alt {
            self.toggle_pip(window, cx);
            cx.notify();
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
            "t" => self.open_source_dialog(cx),
            "l" => self.toggle_queue(cx),
            "?" => {
                self.show_help = true;
                self.show_settings = false;
            }
            "[" if event.keystroke.modifiers.shift => self.adjust_delay(true, -0.1, cx),
            "]" if event.keystroke.modifiers.shift => self.adjust_delay(true, 0.1, cx),
            "[" => self.nudge_speed(1.0 / 1.1, cx),
            "]" => self.nudge_speed(1.1, cx),
            "\\" => self.set_speed_value(1.0, cx),
            "f" | "f11" => window.toggle_fullscreen(),
            "." => self.frame_step(cx),
            "v" => self.screenshot(cx),
            "i" => {
                self.show_media_info = !self.show_media_info;
                self.show_settings = false;
                self.show_help = false;
            }
            "a" => self.toggle_ab_loop(cx),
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
                self.show_media_info = false;
                self.show_queue = false;
                self.show_track_menu = false;
                self.show_media_tools = false;
                self.show_error_dialog = false;
                self.show_about = false;
                self.show_continue = false;
                self.show_bookmarks = false;
                self.show_subtitle_sync = false;
                self.show_subtitle_search = false;
                self.show_open_dialog = false;
                self.show_magnet = false;
                self.magnet_session.cancel();
                self.magnet_fetch = None;
                self.torrent_status = None;
                self.resume_prompt = None;
                self.show_smb_browser = false;
                self.show_upnp_browser = false;
                self.show_playlist_save = false;
                self.show_health = false;
                self.show_keybindings = false;
                self.show_auth = false;
                self.show_mini = false;
                self.show_update_banner = false;
                self.show_first_run = false;
                self.show_collections = false;
                self.show_smart_rules = false;
                self.show_sources = false;
                self.show_metadata = false;
                self.show_providers = false;
                self.show_library = false;
                self.palette.update(cx, |view, _| view.close());
                self.open_menu = None;
                self.open_submenu = None;
                if self.fallback_prompt.is_some() {
                    self.resolve_fallback(false);
                }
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
                        .bg(rgb(0x2a2a2a))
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
                    .text_color(if open { rgb(TEXT) } else { rgb(0xd4d4d4) })
                    .bg(if open { rgb(0x2c2c2c) } else { rgb(SURFACE) })
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(0x262626)).text_color(rgb(TEXT)))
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
            .bg(rgb(0x262626))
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
                        "Open magnet link...",
                        "T",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.open_source_dialog(cx);
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(menu_separator())
                    .child(self.menu_item(
                        "mi-smb",
                        ICON_BLANK,
                        "Open network share...",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.open_smb_browser(cx);
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-upnp",
                        ICON_BLANK,
                        "Open UPnP device...",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.open_upnp_browser(cx);
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(menu_separator())
                    .child(self.menu_item(
                        "mi-save-playlist",
                        ICON_BLANK,
                        "Save playlist...",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.open_playlist_save_dialog(cx);
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-load-playlist",
                        ICON_BLANK,
                        "Load playlist...",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.open_playlist_load_dialog(cx);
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
                            if let Some(playback) = &mut this.playback {
                                playback.set_loop_file(this.settings.loop_file);
                            }
                            this.settings_writer.submit(this.settings.clone());
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ));

                let mpv = self.playback.as_ref().and_then(Playback::mpv);
                let (audio_items, subtitle_items, chapter_items) = match mpv {
                    Some(mpv) => (
                        self.track_items(mpv.tracks(), true, cx),
                        self.track_items(mpv.tracks(), false, cx),
                        self.chapter_items(mpv.chapters(), cx),
                    ),
                    None => (
                        self.mpv_required_items(cx),
                        self.mpv_required_items(cx),
                        self.mpv_required_items(cx),
                    ),
                };
                let (sub_delay, audio_delay) = mpv
                    .map(|m| (m.sub_delay(), m.audio_delay()))
                    .unwrap_or((0.0, 0.0));
                let loop_label = match (self.ab_loop_a, self.ab_loop_b) {
                    (None, _) => "A-B loop: off".to_owned(),
                    (Some(_), None) => "A-B loop: A set".to_owned(),
                    _ => "A-B loop: active".to_owned(),
                };
                panel = panel
                    .child(menu_separator())
                    .child(self.submenu_root(SubmenuId::Audio, "Audio track", audio_items, cx))
                    .child(self.submenu_root(
                        SubmenuId::Subtitle,
                        "Subtitle track",
                        subtitle_items,
                        cx,
                    ))
                    .child(self.submenu_root(SubmenuId::Chapters, "Chapters", chapter_items, cx))
                    .child(menu_separator())
                    .child(self.menu_item(
                        "mi-sub-delay-down",
                        ICON_BLANK,
                        format!("Subtitle delay ({sub_delay:+.1}s) −0.1"),
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.adjust_delay(true, -0.1, cx);
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-sub-delay-up",
                        ICON_BLANK,
                        format!("Subtitle delay ({sub_delay:+.1}s) +0.1"),
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.adjust_delay(true, 0.1, cx);
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-audio-delay-down",
                        ICON_BLANK,
                        format!("Audio delay ({audio_delay:+.1}s) −0.1"),
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.adjust_delay(false, -0.1, cx);
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-audio-delay-up",
                        ICON_BLANK,
                        format!("Audio delay ({audio_delay:+.1}s) +0.1"),
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.adjust_delay(false, 0.1, cx);
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-delay-reset",
                        ICON_RESET,
                        "Reset audio/subtitle delay",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.reset_delay(true, cx);
                            this.reset_delay(false, cx);
                        }),
                    ))
                    .child(menu_separator())
                    .child(self.menu_item(
                        "mi-ab-loop",
                        ICON_BLANK,
                        loop_label,
                        "A",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.toggle_ab_loop(cx);
                            this.close_menus();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-frame-step",
                        ICON_BLANK,
                        "Frame step",
                        ".",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.frame_step(cx);
                            this.close_menus();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-screenshot",
                        ICON_BLANK,
                        "Screenshot",
                        "V",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.screenshot(cx);
                            this.close_menus();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-tracks",
                        ICON_BLANK,
                        "Tracks & subtitles...",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.feed_track_menu(cx);
                            this.show_track_menu = true;
                            this.close_menus();
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-bookmarks",
                        ICON_BLANK,
                        "Bookmarks...",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.open_bookmarks(cx);
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-subtitle-sync",
                        ICON_BLANK,
                        "Subtitle timing...",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.open_subtitle_sync(cx);
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-subtitle-search",
                        ICON_BLANK,
                        "Subtitle search...",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.open_subtitle_search(cx);
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-media-info",
                        ICON_BLANK,
                        "Media information",
                        "I",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.show_media_info = true;
                            this.show_settings = false;
                            this.show_help = false;
                            this.close_menus();
                            cx.notify();
                        }),
                    ));
            }
            MenuId::View => {
                panel = panel
                    .child(self.menu_item(
                        "mi-library",
                        if self.show_library {
                            ICON_CHECK
                        } else {
                            ICON_BLANK
                        },
                        "Library",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            if !this.settings.library_enabled {
                                this.notice = Some("Library is disabled in settings.".into());
                            } else {
                                this.show_library = !this.show_library;
                                this.show_queue = false;
                            }
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-sources",
                        ICON_BLANK,
                        "Library sources...",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            if !this.settings.library_enabled {
                                this.notice = Some("Library is disabled in settings.".into());
                            } else {
                                this.show_sources = true;
                                this.show_queue = false;
                                cx.notify();
                            }
                            this.open_menu = None;
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-collections",
                        ICON_BLANK,
                        "Collections...",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.open_collections(cx);
                            this.open_menu = None;
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-smart-rules",
                        ICON_BLANK,
                        "Smart playlists...",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.open_smart_rules(cx);
                            this.open_menu = None;
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-metadata",
                        ICON_BLANK,
                        "Edit metadata...",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.open_metadata_editor(None, cx);
                            this.open_menu = None;
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-providers",
                        ICON_BLANK,
                        "Metadata providers...",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.open_provider_config(cx);
                            this.open_menu = None;
                        }),
                    ))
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
                            this.toggle_queue(cx);
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-pip",
                        if self.pip_open {
                            ICON_CHECK
                        } else {
                            ICON_BLANK
                        },
                        "Picture in picture",
                        "Alt+P",
                        cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.toggle_pip(window, cx);
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-continue",
                        ICON_BLANK,
                        "Continue watching...",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            if !this.settings.library_enabled {
                                this.notice = Some("Library is disabled in settings.".into());
                            } else {
                                this.feed_continue_watching(cx);
                                this.show_continue = true;
                                this.show_queue = false;
                            }
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-media-tools",
                        ICON_BLANK,
                        "Media tools...",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.feed_media_tools(cx);
                            this.show_media_tools = true;
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-health",
                        ICON_BLANK,
                        "Health check...",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.open_health(cx);
                            this.open_menu = None;
                            cx.notify();
                        }),
                    ))
                    .child(self.menu_item(
                        "mi-keybindings",
                        ICON_BLANK,
                        "Keybindings...",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.open_keybindings(cx);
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
                panel = panel
                    .child(self.menu_item(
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
                    ))
                    .child(self.menu_item(
                        "mi-about",
                        ICON_BLANK,
                        "About Nova Player",
                        "",
                        cx.listener(|this, _: &ClickEvent, _, cx| this.open_about(cx)),
                    ));
            }
        }
        panel
    }

    fn menu_item(
        &self,
        id: impl Into<gpui::ElementId>,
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
            .hover(|s| s.bg(rgb(0x303030)))
            .child(
                div()
                    .w(px(16.0))
                    .font_family(ICON_FONT)
                    .text_size(px(13.0))
                    .text_color(rgb(0xababab))
                    .child(icon),
            )
            .child(div().flex_1().child(label))
            .when(!shortcut.is_empty(), |this| {
                this.child(
                    div()
                        .text_size(px(10.5))
                        .text_color(rgb(0x6f6f6f))
                        .child(shortcut),
                )
            })
            .on_click(on_click)
    }

    /// A nested Playback-menu panel. Items are supplied prebuilt so callers can
    /// capture their own track/chapter ids in the click handlers.
    fn submenu_root(
        &self,
        id: SubmenuId,
        label: &'static str,
        items: Vec<gpui::AnyElement>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let open = self.open_submenu == Some(id);
        let item_id: gpui::ElementId = gpui::ElementId::Name(format!("submenu-{id:?}").into());
        div()
            .relative()
            .id(gpui::ElementId::Name(
                format!("submenu-hover-{id:?}").into(),
            ))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered && this.open_submenu != Some(id) {
                    this.open_submenu = Some(id);
                    cx.notify();
                }
            }))
            .child(self.menu_item(
                item_id,
                ICON_CHEVRON,
                label,
                "",
                cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.open_submenu = if this.open_submenu == Some(id) {
                        None
                    } else {
                        Some(id)
                    };
                    cx.notify();
                }),
            ))
            .when(open, |this| {
                this.child(
                    div()
                        .id(gpui::ElementId::Name(format!("submenu-list-{id:?}").into()))
                        .absolute()
                        .left(px(248.0))
                        .top(px(0.0))
                        .w(px(248.0))
                        .max_h(px(320.0))
                        .overflow_y_scroll()
                        .py(px(6.0))
                        .bg(rgb(0x262626))
                        .border_1()
                        .border_color(rgb(BORDER))
                        .rounded_lg()
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .occlude()
                        .children(items),
                )
            })
    }

    fn mpv_required_items(&self, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        vec![self
            .menu_item(
                "track-mpv-only",
                ICON_BLANK,
                "Requires the mpv backend",
                "",
                cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.close_menus();
                    cx.notify();
                }),
            )
            .into_any_element()]
    }

    fn track_items(
        &self,
        tracks: Vec<MpvTrack>,
        audio: bool,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        let current = self
            .playback
            .as_ref()
            .and_then(Playback::mpv)
            .and_then(|mpv| {
                if audio {
                    mpv.audio_track()
                } else {
                    mpv.subtitle_track()
                }
            });
        let mut items = Vec::new();
        let off_id: gpui::ElementId = if audio {
            gpui::ElementId::Name("track-audio-off".into())
        } else {
            gpui::ElementId::Name("track-sub-off".into())
        };
        items.push(
            self.menu_item(
                off_id,
                if current.is_none() {
                    ICON_CHECK
                } else {
                    ICON_BLANK
                },
                "Off",
                "",
                cx.listener(move |this, _: &ClickEvent, _, cx| {
                    if audio {
                        this.select_audio_track(None, cx);
                    } else {
                        this.apply_subtitle_choice(SubtitleChoice::Off, cx);
                        this.close_menus();
                    }
                }),
            )
            .into_any_element(),
        );
        let wanted = if audio { "audio" } else { "sub" };
        for (index, track) in tracks.into_iter().filter(|t| t.kind == wanted).enumerate() {
            let id = track.id;
            let label = if !track.title.is_empty() {
                track.title.clone()
            } else if !track.language.is_empty() {
                format!(
                    "{} ({}){}",
                    track.language,
                    track.id,
                    if track.external { " · sidecar" } else { "" }
                )
            } else {
                format!(
                    "Track {}{}",
                    track.id,
                    if track.external { " · sidecar" } else { "" }
                )
            };
            let item_id: gpui::ElementId = gpui::ElementId::named_usize(
                if audio { "track-audio" } else { "track-sub" },
                index,
            );
            items.push(
                self.menu_item(
                    item_id,
                    if current == Some(id) {
                        ICON_CHECK
                    } else {
                        ICON_BLANK
                    },
                    label,
                    "",
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        if audio {
                            this.select_audio_track(Some(id), cx);
                        } else {
                            this.apply_subtitle_choice(SubtitleChoice::Embedded(id as u32), cx);
                            this.close_menus();
                        }
                    }),
                )
                .into_any_element(),
            );
        }
        items
    }

    fn chapter_items(
        &self,
        chapters: Vec<MpvChapter>,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        let current = self
            .playback
            .as_ref()
            .and_then(Playback::mpv)
            .and_then(|mpv| mpv.chapter());
        if chapters.is_empty() {
            return vec![self
                .menu_item(
                    "chapter-none",
                    ICON_BLANK,
                    "No chapters",
                    "",
                    cx.listener(|_, _: &ClickEvent, _, _| {}),
                )
                .into_any_element()];
        }
        chapters
            .into_iter()
            .map(|chapter| {
                let label = if chapter.title.is_empty() {
                    format!("{} — {}", chapter.index + 1, fmt_time(chapter.time))
                } else {
                    format!("{} — {}", chapter.title, fmt_time(chapter.time))
                };
                let id: gpui::ElementId =
                    gpui::ElementId::named_usize("chapter", chapter.index as usize);
                let time = chapter.time;
                self.menu_item(
                    id,
                    if current == Some(chapter.index) {
                        ICON_CHECK
                    } else {
                        ICON_BLANK
                    },
                    label,
                    "",
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.goto_chapter(time, cx);
                    }),
                )
                .into_any_element()
            })
            .collect()
    }

    fn hud(&self, window_width: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let duration = self.playback_duration();
        let position = self
            .playback
            .as_ref()
            .map(Playback::position)
            .unwrap_or(0.0);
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
            // Grab the HUD anywhere on this strip to move the window.
            .child(
                div()
                    .id("hud-drag-handle")
                    .w_full()
                    .h(px(9.0))
                    .mb(px(-2.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_move()
                    .window_control_area(WindowControlArea::Drag)
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::start_window_drag))
                    .child(
                        div()
                            .w(px(32.0))
                            .h(px(3.0))
                            .rounded_full()
                            .bg(rgb(0x4a4a4a)),
                    ),
            )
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
                                    .bg(rgb(0x3a3a3a))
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
                    .child(
                        div()
                            .id("hud-drag-spacer")
                            .flex_1()
                            .h_full()
                            .cursor_move()
                            .window_control_area(WindowControlArea::Drag)
                            .on_mouse_down(MouseButton::Left, cx.listener(Self::start_window_drag)),
                    )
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
                                    .bg(rgb(0x3a3a3a))
                                    .child(
                                        div()
                                            .absolute()
                                            .left(px(0.0))
                                            .top(px(0.0))
                                            .h(px(4.0))
                                            .w(relative(volume))
                                            .rounded_full()
                                            .bg(if self.settings.muted {
                                                rgb(0x6f6f6f)
                                            } else {
                                                rgb(0xd4d4d4)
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
                            this.toggle_queue(cx);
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
            .bg(rgb(0xfafafa))
            .text_color(rgb(0x161616))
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
            .text_color(rgb(0xd4d4d4))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(0x2c2c2c)).text_color(rgb(0xffffff)))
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
            .bg(rgb(0x2a2a2a))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(10.5))
            .text_color(rgb(0xd4d4d4))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(0x343434)).text_color(rgb(0xffffff)))
            .child(fmt_speed(self.settings.speed))
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.cycle_speed(cx)))
    }

    fn settings_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let card = div()
            .occlude()
            .w(px(760.0))
            .max_w(relative(0.92))
            .h(relative(0.78))
            .min_h(px(360.0))
            .max_h(px(720.0))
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
                    .min_h(px(0.0))
                    .overflow_hidden()
                    .child(self.settings_view.clone()),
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
                    .child(help_row("T", "Open magnet link"))
                    .child(help_row("Ctrl+S", "Settings"))
                    .child(help_row("Shift + [ / ]", "Subtitle delay -/+ 0.1 s"))
                    .child(help_row("A", "Set A-B loop (repeat to clear)"))
                    .child(help_row(".", "Frame step"))
                    .child(help_row("V", "Screenshot"))
                    .child(help_row("I", "Media information"))
                    .child(help_row("Q", "Quit"))
                    .child(help_row("Esc", "Close menu or dialog")),
            );
        self.modal_backdrop("help-backdrop", card, cx)
    }

    fn media_info_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let probe = self.playback.as_ref().map(Playback::info);
        let mpv_info = self
            .playback
            .as_ref()
            .and_then(Playback::mpv)
            .map(|m| m.media_info());
        // Own the strings: GPUI keeps these elements past this borrow.
        let title = mpv_info
            .as_ref()
            .and_then(|m| (!m.title.is_empty()).then(|| m.title.clone()))
            .or_else(|| probe.and_then(|p| p.title.clone()))
            .unwrap_or_else(|| self.title.to_string());
        let container = mpv_info
            .as_ref()
            .map(|m| m.container.clone())
            .unwrap_or_default();
        let video_codec = mpv_info
            .as_ref()
            .map(|m| m.video_codec.clone())
            .unwrap_or_default();
        let audio_codec = mpv_info
            .as_ref()
            .map(|m| m.audio_codec.clone())
            .unwrap_or_default();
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
                            .child("Media information"),
                    )
                    .child(self.icon_button(
                        "close-media-info",
                        ICON_CLOSE,
                        30.0,
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.show_media_info = false;
                            cx.notify();
                        }),
                    )),
            )
            .child(
                div()
                    .id("media-info-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .px(px(18.0))
                    .py(px(8.0))
                    .child(info_row("Title", title))
                    .child(info_row("Backend", playback::backend_label(&self.settings)))
                    .child(info_row("Container", container))
                    .child(info_row("Video", video_codec))
                    .child(info_row("Audio", audio_codec))
                    .child(info_row(
                        "Resolution",
                        match mpv_info.as_ref().map(|m| (m.width, m.height)) {
                            Some((w, h)) if w > 0 && h > 0 => format!("{w}x{h}"),
                            _ => probe
                                .map(|p| format!("{}x{}", p.width, p.height))
                                .unwrap_or_default(),
                        },
                    ))
                    .child(info_row(
                        "Frame rate",
                        mpv_info
                            .as_ref()
                            .filter(|m| m.fps > 0.0)
                            .map(|m| format!("{:.3} fps", m.fps))
                            .unwrap_or_default(),
                    ))
                    .child(info_row("Duration", fmt_time(self.playback_duration()))),
            );
        self.modal_backdrop("media-info-backdrop", card, cx)
    }

    fn fallback_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(request) = &self.fallback_prompt else {
            return div().into_any_element();
        };
        let card = div()
            .occlude()
            .w(px(440.0))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_lg()
            .shadow_lg()
            .flex()
            .flex_col()
            .child(
                div()
                    .px(px(18.0))
                    .pt(px(16.0))
                    .text_size(px(16.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("mpv is unavailable"),
            )
            .child(
                div()
                    .px(px(18.0))
                    .py(px(12.0))
                    .text_size(px(12.0))
                    .text_color(rgb(0xd4d4d4))
                    .child(format!(
                        "{}. Reopen “{}” at {} with the native FFmpeg engine?",
                        request.reason,
                        request.title,
                        fmt_time(request.start_at)
                    )),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(8.0))
                    .px(px(18.0))
                    .pb(px(16.0))
                    .child(
                        div()
                            .id("fallback-cancel")
                            .h(px(30.0))
                            .px(px(12.0))
                            .rounded_md()
                            .bg(rgb(0x333333))
                            .flex()
                            .items_center()
                            .text_size(px(12.0))
                            .cursor_pointer()
                            .child("Cancel")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.resolve_fallback(false);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("fallback-accept")
                            .h(px(30.0))
                            .px(px(12.0))
                            .rounded_md()
                            .bg(rgb(ACCENT))
                            .text_color(rgb(0x181818))
                            .border_2()
                            .border_color(rgb(TEXT))
                            .flex()
                            .items_center()
                            .text_size(px(12.0))
                            .cursor_pointer()
                            .child("Use native engine")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.resolve_fallback(true);
                                cx.notify();
                            })),
                    ),
            );
        div()
            .id("fallback-backdrop")
            .absolute()
            .inset_0()
            .bg(rgba(0x000000b4))
            .flex()
            .items_center()
            .justify_center()
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                // A click outside the card means "no", not a silent switch.
                this.resolve_fallback(false);
                cx.notify();
            }))
            .child(card)
            .into_any_element()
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
                this.show_media_info = false;
                this.open_menu = None;
                cx.notify();
            }))
            .child(card)
    }

    fn queue_panel(&self) -> impl IntoElement {
        div()
            .absolute()
            .top(px(52.0))
            .right(px(16.0))
            .bottom(px(126.0))
            .w(px(360.0))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_lg()
            .shadow_lg()
            .flex()
            .flex_col()
            .occlude()
            .child(self.playlist_view.clone())
    }

    fn library_panel(&self, top: f32) -> impl IntoElement {
        div()
            .absolute()
            .top(px(top))
            .left_0()
            .right_0()
            .bottom(px(VIDEO_BOTTOM_RESERVE))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_lg()
            .overflow_hidden()
            .occlude()
            .child(self.library.clone())
    }

    fn empty_state(&self, top: f32, cx: &mut Context<Self>) -> impl IntoElement {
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
                    .text_color(rgb(0x141414))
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
                    .text_color(rgb(0x6f6f6f))
                    .child("O  Open")
                    .child("T  Torrent")
                    .child("Ctrl+S  Settings"),
            )
            .child(
                div()
                    .id("empty-library")
                    .mt(px(4.0))
                    .px(px(14.0))
                    .py(px(7.0))
                    .rounded_md()
                    .bg(rgb(0x2a2a2a))
                    .text_size(px(11.5))
                    .text_color(rgb(0xd4d4d4))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(0x343434)).text_color(rgb(TEXT)))
                    .child("Browse library")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        if !this.settings.library_enabled {
                            this.notice = Some("Library is disabled in settings.".into());
                        } else if this.library_sources.visible().is_empty() {
                            this.show_sources = true;
                            this.show_queue = false;
                            this.show_library = true;
                            this.close_menus();
                        } else {
                            this.show_library = true;
                            this.show_queue = false;
                        }
                        cx.notify();
                    })),
            )
    }

    fn torrent_loading(&self) -> impl IntoElement {
        let status = self
            .torrent_status
            .clone()
            .or_else(|| self.network_status.clone())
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

    fn frame_step(&mut self, cx: &mut Context<Self>) {
        if let Some(mpv) = self.playback.as_mut().and_then(Playback::mpv_mut) {
            mpv.frame_step();
            self.paused = true;
        }
        cx.notify();
    }

    fn screenshot(&mut self, cx: &mut Context<Self>) {
        if let Some(mpv) = self.playback.as_mut().and_then(Playback::mpv_mut) {
            mpv.screenshot();
            self.notice = Some("Screenshot saved (mpv screenshot directory)".into());
        }
        cx.notify();
    }

    fn toggle_ab_loop(&mut self, cx: &mut Context<Self>) {
        let at = self
            .playback
            .as_ref()
            .map(Playback::position)
            .unwrap_or(0.0);
        let (a, b) = match (self.ab_loop_a, self.ab_loop_b) {
            (None, _) => (Some(at), None),
            (Some(_), None) => (self.ab_loop_a, Some(at)),
            _ => (None, None),
        };
        if let Some(mpv) = self.playback.as_mut().and_then(Playback::mpv_mut) {
            mpv.set_ab_loop(a, b);
        }
        self.ab_loop_a = a;
        self.ab_loop_b = b;
        cx.notify();
    }

    fn select_audio_track(&mut self, id: Option<i64>, cx: &mut Context<Self>) {
        if let Some(mpv) = self.playback.as_mut().and_then(Playback::mpv_mut) {
            mpv.select_audio_track(id);
        }
        self.close_menus();
        cx.notify();
    }

    fn select_subtitle_track(&mut self, id: Option<i64>, cx: &mut Context<Self>) {
        if let Some(mpv) = self.playback.as_mut().and_then(Playback::mpv_mut) {
            mpv.select_subtitle_track(id);
        }
        self.close_menus();
        cx.notify();
    }

    fn goto_chapter(&mut self, time: f64, cx: &mut Context<Self>) {
        self.seek_absolute(time, cx);
        self.close_menus();
        cx.notify();
    }

    fn adjust_delay(&mut self, subtitle: bool, delta: f64, cx: &mut Context<Self>) {
        if let Some(mpv) = self.playback.as_mut().and_then(Playback::mpv_mut) {
            if subtitle {
                mpv.add_sub_delay(delta);
            } else {
                mpv.add_audio_delay(delta);
            }
        }
        cx.notify();
    }

    fn reset_delay(&mut self, subtitle: bool, cx: &mut Context<Self>) {
        if let Some(mpv) = self.playback.as_mut().and_then(Playback::mpv_mut) {
            if subtitle {
                mpv.set_sub_delay(0.0);
            } else {
                mpv.set_audio_delay(0.0);
            }
        }
        cx.notify();
    }

    fn close_menus(&mut self) {
        self.open_menu = None;
        self.open_submenu = None;
    }

    fn set_speed_value(&mut self, speed: f32, cx: &mut Context<Self>) {
        let speed = speed.clamp(0.05, 16.0);
        self.settings.speed = speed;
        if let Some(playback) = &mut self.playback {
            playback.set_speed(speed);
        }
        self.remember_current();
        cx.notify();
    }

    fn nudge_speed(&mut self, factor: f32, cx: &mut Context<Self>) {
        self.set_speed_value(self.settings.speed * factor, cx);
    }
}

impl Drop for GpuiPlayer {
    fn drop(&mut self) {
        // Explicit shutdown first: RAII alone would disable SMTC only after the
        // rest of the view had already gone away.
        if let Some(smtc) = self.smtc.take() {
            smtc.shutdown();
        }
        if let Some(tray) = self.tray.as_mut() {
            let _ = tray.delete();
        }
        self.settings_writer.submit(self.settings.clone());
        self.settings_writer
            .submit_window_state(self.window_state.clone());
        self.settings_writer.shutdown();
        if let Some(overlay) = self.overlay.take() {
            crate::win32::destroy_video_overlay(overlay);
        }
    }
}

/// Remove queue indices in descending order so earlier positions stay valid.
/// Returns the surviving queue and the position of the old current item.
fn remove_queue_indices<T>(items: Vec<T>, current: usize, indices: &[usize]) -> (Vec<T>, usize) {
    let mut removed_current = false;
    let mut queue = items;
    let mut current = current;
    let mut seen = BTreeSet::new();
    for &index in indices.iter().rev() {
        if index >= queue.len() || !seen.insert(index) {
            continue;
        }
        if index < current {
            current -= 1;
        } else if index == current {
            removed_current = true;
        }
        queue.remove(index);
    }
    if removed_current {
        current = current.min(queue.len().saturating_sub(1));
    }
    (queue, current)
}

/// Open a trusted link or file with the shell. URLs come from fixed About
/// links / dependency install pages; never pass user-edited text here.
fn open_external(target: impl AsRef<std::ffi::OsStr>) -> Result<(), String> {
    std::process::Command::new("explorer")
        .arg(target.as_ref())
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Could not open: {error}"))
}

fn reorder_queue<T>(items: &mut Vec<T>, from: usize, to: usize) -> bool {
    if from >= items.len() || to >= items.len() || from == to {
        return false;
    }
    let item = items.remove(from);
    items.insert(to, item);
    true
}

fn reorder_by_indices<T>(items: &[T], order: &[usize]) -> Vec<T>
where
    T: Clone,
{
    order
        .iter()
        .filter_map(|&index| items.get(index).cloned())
        .collect()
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
    text.starts_with("magnet:") || crate::probe::classify_source(path).is_remote() || path.is_file()
}

fn persisted_playlist(playlist: &[PathBuf], current: usize) -> (Vec<String>, usize) {
    let mut saved = Vec::new();
    let mut saved_index = 0;
    for (index, path) in playlist.iter().enumerate() {
        if let Some(source) = crate::probe::session_source(path) {
            if index == current {
                saved_index = saved.len();
            }
            saved.push(source);
        }
    }
    (saved, saved_index)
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

fn help_row(keys: &'static str, action: &'static str) -> gpui::Div {
    div()
        .h(px(34.0))
        .flex()
        .items_center()
        .justify_between()
        .border_b_1()
        .border_color(rgb(0x2a2a2a))
        .child(
            div()
                .text_size(px(11.5))
                .text_color(rgb(0xd4d4d4))
                .child(keys),
        )
        .child(
            div()
                .text_size(px(11.5))
                .text_color(rgb(MUTED))
                .child(action),
        )
}

fn info_row(label: &'static str, value: impl Into<gpui::SharedString>) -> gpui::Div {
    div()
        .h(px(30.0))
        .flex()
        .items_center()
        .justify_between()
        .border_b_1()
        .border_color(rgb(0x2a2a2a))
        .child(
            div()
                .text_size(px(11.5))
                .text_color(rgb(MUTED))
                .child(label),
        )
        .child(
            div()
                .max_w(px(300.0))
                .overflow_hidden()
                .text_size(px(11.5))
                .text_color(rgb(TEXT))
                .child(value.into()),
        )
}

fn entry_label(path: &Path) -> String {
    let text = path.to_string_lossy();
    if text.starts_with("magnet:") {
        return "Magnet stream".into();
    }
    if matches!(
        crate::probe::classify_source(path),
        crate::probe::SourceProtocol::Smb | crate::probe::SourceProtocol::Unc
    ) {
        return crate::net_smb::display_source(path);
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

/// Aspect-fit rectangle inside the reserved video area, in logical pixels,
/// relative to that area's top-left. The same geometry drives the native image
/// and the mpv overlay, so switching engines never shifts the picture.
fn video_rect(
    available_w: f32,
    available_h: f32,
    video: Option<(u32, u32)>,
) -> (f32, f32, f32, f32) {
    let (available_w, available_h) = (available_w.max(1.0), available_h.max(1.0));
    if let Some((w, h)) = video.filter(|(w, h)| *w > 0 && *h > 0) {
        let scale = (available_w / w as f32).min(available_h / h as f32);
        let (w, h) = (w as f32 * scale, h as f32 * scale);
        return ((available_w - w) / 2.0, (available_h - h) / 2.0, w, h);
    }
    (0.0, 0.0, available_w, available_h)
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

fn frame_to_image(frame: VideoFrame) -> Option<Arc<RenderImage>> {
    // The engine emits BGRA, which is exactly what GPUI uploads.
    let buffer = image::RgbaImage::from_raw(frame.width, frame.height, frame.bgra)?;
    let frame = Frame::new(buffer);
    Some(Arc::new(RenderImage::new(SmallVec::from_elem(frame, 1))))
}

impl Render for GpuiPlayer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(old) = self.retired_image.take() {
            cx.drop_image(old, Some(window));
        }
        if !self.focused_once {
            window.focus(&self.focus);
            self.focused_once = true;
        }
        self.poll_torrent(window);
        if self.show_magnet {
            self.sync_magnet_view(cx);
        }
        self.poll_queue(window, cx);
        self.poll_network(window, cx);
        if let Some(hwnd) = self.hwnd {
            if !unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(hwnd)).as_bool() } {
                self.hwnd = None;
                self.installed_hwnd = None;
                self.message_bridge = None;
                self.smtc = None;
                self.media_hotkeys = None;
                self.tray = None;
                self.tray_tried = false;
            }
        }
        if self.hwnd.is_none() {
            self.hwnd = crate::win32::find_main_window();
        }
        if let Some(hwnd) = self.hwnd {
            if self.installed_hwnd != Some(hwnd) {
                self.message_bridge = None;
                self.smtc = None;
                self.media_hotkeys = None;
                self.tray = None;
                self.tray_tried = false;
                crate::win32::apply_window_chrome(hwnd, false);
                if let Ok(exe) = std::env::current_exe() {
                    let icon = exe.parent().map(|dir| dir.join("assets").join("nova.ico"));
                    if let Some(icon) = icon {
                        crate::win32::set_window_icon(hwnd, &icon);
                    }
                }
                self.ensure_message_bridge(hwnd);
                self.ensure_tray(hwnd);
                self.installed_hwnd = Some(hwnd);
            }
        }
        self.drain_shell_messages(window, cx);
        self.drain_smtc(window, cx);
        self.sync_smtc();
        self.sync_mini_transport(cx);
        self.poll_tray(window, cx);
        self.drain_settings_writer_events();
        self.drain_open_dialog_events(cx);
        self.drain_magnet_events(cx);
        let policy = self.mini.window_policy();
        if self.last_window_policy != Some(policy) {
            if let Some(hwnd) = self.hwnd {
                crate::win32::apply_window_policy(hwnd, policy);
            }
            self.last_window_policy = Some(policy);
        }
        let focused = self.focus.is_focused(window);
        if focused && !self.was_focused {
            if let (Some(hwnd), Some(taskbar)) = (self.hwnd, self.taskbar.as_mut()) {
                taskbar.stop_flash(hwnd);
            }
        }
        self.was_focused = focused;
        if let Some(document) = self.ass_pending.take() {
            let ass = self.ass_overlay.clone();
            ass.update(cx, |view, cx| view.set_document(document, cx));
        }
        self.poll_library(window, cx);
        self.drain_library_view_events(cx);
        self.drain_sources_events(cx);
        self.drain_metadata_events(cx);
        self.drain_provider_events(cx);
        self.drain_collections_events(cx);
        self.drain_smart_rule_events(cx);
        self.drain_bookmarks_events(cx);
        self.drain_subtitle_sync_events(cx);
        self.drain_subtitle_search_events(cx);
        self.drain_smb_browser_events(cx);
        self.drain_upnp_browser_events(cx);
        self.drain_playlist_save_events(cx);
        self.drain_health_events(cx);
        self.drain_keybindings_events(cx);
        self.drain_auth_events(cx);
        self.drain_mini_events(cx);
        self.drain_pip_events(window, cx);
        self.drain_update_banner_events(cx);
        self.drain_first_run_events(cx);
        self.poll_updater(cx);
        self.poll_tool_updates(cx);
        self.poll_tool_install(cx);
        self.sync_toasts(cx);
        if self.osd.read(cx).visible() {
            window.request_animation_frame();
        }
        if self
            .message_bridge
            .as_ref()
            .is_some_and(|bridge| bridge.has_pending())
        {
            window.request_animation_frame();
        }
        // A first-render command-line open may have waited for the HWND.
        if self.hwnd.is_some() {
            if let Some(pending) = self.pending_open.take() {
                self.open_media_titled(&pending.path, pending.title);
            }
        }

        let window_title = if self.playback.is_none() {
            "Nova Player".to_string()
        } else {
            format!("{} - Nova Player", self.title)
        };
        if window_title != self.last_window_title {
            window.set_window_title(&window_title);
            self.last_window_title = window_title;
        }
        if self.playback.is_some() && self.last_session_save.elapsed() >= Duration::from_secs(10) {
            self.remember_current();
        }
        let finished = self
            .playback
            .as_ref()
            .map(|p| !self.paused && p.eof_reached())
            .unwrap_or(false);
        if finished && !self.settings.loop_file {
            self.advance_next(cx);
        }

        let mut mpv_exited = false;
        if let Some(playback) = &mut self.playback {
            if playback.is_mpv() {
                if self.last_mpv_sync.elapsed() >= Duration::from_millis(500) {
                    if let Some(mpv) = playback.mpv() {
                        mpv.sync_state();
                    }
                    self.last_mpv_sync = Instant::now();
                }
                mpv_exited = !playback.is_alive();
            }
        }
        if mpv_exited {
            let at = self
                .playback
                .as_ref()
                .map(Playback::position)
                .unwrap_or(0.0);
            let path = self
                .playing_source
                .clone()
                .or_else(|| self.playlist.get(self.playlist_index).cloned())
                .unwrap_or_default();
            let title = self.title.to_string();
            self.close_playback();
            self.ask_fallback(&path, title, at, "mpv exited unexpectedly");
        }

        // Read the counter before draining: a frame that lands during the
        // drain bumps it again and wakes the pump on the next compositor tick.
        let sent = self.playback.as_ref().map_or(0, Playback::frames_sent);
        let counter = self.playback.as_ref().and_then(Playback::frame_counter);
        let has_video = self.playback.as_ref().is_some_and(Playback::has_video)
            && !self.settings.video_disabled();
        if let Some(frame) = self.playback.as_ref().and_then(Playback::try_recv_frame) {
            let size = (frame.width as f32, frame.height as f32);
            if let Some(image) = frame_to_image(frame) {
                if let Some(old) = self.image.replace(image) {
                    // A new RenderImage gets a new id; without removing the old
                    // one, GPUI keeps its texture in the atlas forever.
                    cx.drop_image(old, Some(window));
                }
            }
            self.video_size = Some(size);
            self.sync_pip_video(cx);
        }
        if self.playback.is_some() && !self.paused {
            if let Some(counter) = counter.filter(|_| has_video) {
                self.frame_pump.observe(sent);
                self.frame_pump.ensure_armed(window, counter);
            } else {
                // No frame counter to follow (mpv or audio-only): keep the
                // transport clock and HUD moving every compositor tick.
                self.frame_pump.detach();
                window.request_animation_frame();
            }
        } else {
            self.frame_pump.detach();
        }
        // A local/remote open or queue replacement is in flight. Keep polling
        // its receiver after the previous playback closed; EOF auto-advance
        // closes playback inside this render and cannot rely on the video pump.
        if self.network_rx.is_some() || self.queue_rx.is_some() {
            window.request_animation_frame();
        }
        if self.library_scans_pending == 0 {
            if let (Some(hwnd), Some(taskbar)) = (self.hwnd, self.taskbar.as_mut()) {
                let state = TaskbarState::from_playback(
                    self.playback.is_some() && !self.paused,
                    self.playback
                        .as_ref()
                        .map(Playback::position)
                        .unwrap_or(0.0),
                    self.playback
                        .as_ref()
                        .map(Playback::duration)
                        .unwrap_or(0.0),
                    self.error.is_some(),
                );
                taskbar.apply(hwnd, state, Instant::now());
            }
        }
        if self.last_window_state_save.elapsed().as_secs_f32() > 1.0 {
            self.last_window_state_save = Instant::now();
            self.save_window_state(window);
        }
        let window_width = f32::from(window.bounds().size.width);
        let fullscreen = matches!(window.window_bounds(), WindowBounds::Fullscreen(_));
        let menu_height = if fullscreen { 0.0 } else { 38.0 };
        let video_area = (
            window_width,
            (f32::from(window.bounds().size.height) - menu_height - VIDEO_BOTTOM_RESERVE).max(1.0),
        );
        let video = self
            .playback
            .as_ref()
            .and_then(Playback::mpv)
            .and_then(|m| m.video_size())
            .or_else(|| {
                self.playback
                    .as_ref()
                    .map(|p| (p.info().width, p.info().height))
                    .filter(|(w, h)| *w > 0 && *h > 0)
            });
        let (video_x, video_y, video_w, video_h) = video_rect(video_area.0, video_area.1, video);
        let time = self
            .playback
            .as_ref()
            .map(Playback::position)
            .unwrap_or(0.0);
        let is_native = self
            .playback
            .as_ref()
            .is_some_and(|playback| !playback.is_mpv());
        let native_frame =
            if self.settings.subtitles && is_native && self.native_subtitles.is_loaded() {
                let target = RenderTarget {
                    width: f64::from(video_w.max(1.0)),
                    height: f64::from(video_h.max(1.0)),
                };
                let generation = self.native_subtitles.generation();
                Some(self.native_subtitles.frame(generation, time, target))
            } else {
                None
            };
        let cue = if self.settings.subtitles {
            native_frame
                .as_ref()
                .and_then(|frame| frame.active_text.clone())
                .or_else(|| {
                    self.subtitles.as_ref().and_then(|subs| {
                        self.playback
                            .as_ref()
                            .and_then(|p| subs.active(p.position()).map(|text| text.to_owned()))
                    })
                })
        } else {
            None
        };
        let rect = ui_ass::frame_for_video((video_x, video_y, video_w, video_h), menu_height, time);
        let ass = self.ass_overlay.clone();
        if let Some(frame) = native_frame {
            ass.update(cx, |view, cx| view.set_plan(Some(frame.plan), rect, cx));
        } else {
            ass.update(cx, |view, cx| view.set_frame(rect, cx));
        }
        let overlay_blocked = self.torrent_status.is_some()
            || self.network_status.is_some()
            || self.show_queue
            || self.show_library
            || self.show_sources
            || self.show_metadata
            || self.show_providers
            || self.show_collections
            || self.show_smart_rules
            || self.show_bookmarks
            || self.show_subtitle_sync
            || self.show_subtitle_search
            || self.show_open_dialog
            || self.show_magnet
            || self.resume_prompt.is_some()
            || self.show_smb_browser
            || self.show_upnp_browser
            || self.show_playlist_save
            || self.show_health
            || self.show_keybindings
            || self.show_auth
            || self.show_mini
            || self.show_update_banner
            || self.show_first_run
            || self.show_settings
            || self.show_help
            || self.show_media_info
            || self.open_menu.is_some()
            || self.open_submenu.is_some()
            || self.fallback_prompt.is_some();
        if let (Some(overlay), Some(hwnd)) = (self.overlay, self.hwnd) {
            if self.playback.as_ref().is_some_and(Playback::is_mpv) && !overlay_blocked {
                let scale = window.scale_factor();
                let px = |value: f32| (value * scale).round() as i32;
                crate::win32::place_video_overlay(
                    overlay,
                    hwnd,
                    px(video_x),
                    px(menu_height + video_y),
                    px(video_w),
                    px(video_h),
                    true,
                );
                crate::win32::harden_overlay_children(overlay);
            } else {
                crate::win32::hide_video_overlay(overlay);
            }
        }
        let ui_scale = self.settings.ui_text_scale.clamp(0.9, 1.3);
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(0x141414))
            .text_color(rgb(TEXT))
            .text_size(px(13.0 * ui_scale))
            .font_family("Geist")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::handle_key))
            .on_drop::<ExternalPaths>(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                let paths = paths.paths().to_vec();
                if let Some(paths) = this.note_drop(paths) {
                    this.start_queue(paths);
                    cx.notify();
                }
            }))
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
                            if this.open_menu.is_some() || this.open_submenu.is_some() {
                                this.close_menus();
                                cx.notify();
                            }
                            // Keep the fallback notice visible while its card is up.
                            if this.fallback_prompt.is_none() {
                                this.dismiss_toast(cx);
                            }
                        }),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(menu_height))
                            .left_0()
                            .right_0()
                            .bottom(px(VIDEO_BOTTOM_RESERVE))
                            .bg(rgb(0x000000))
                            .child(self.video_element((video_w, video_h))),
                    )
                    // ASS text sits above the video but below every HUD panel.
                    .child(self.ass_overlay.clone())
                    .when(
                        self.playback.is_none() && self.torrent_status.is_none(),
                        |this| this.child(self.empty_state(menu_height, cx)),
                    )
                    .when(self.playback.is_some(), |this| {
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
                    .when(
                        self.torrent_status.is_some() || self.network_status.is_some(),
                        |this| this.child(self.torrent_loading()),
                    )
                    .when(self.show_continue, |this| {
                        this.child(
                            div()
                                .absolute()
                                .top(px(menu_height))
                                .left_0()
                                .right_0()
                                .bottom(px(VIDEO_BOTTOM_RESERVE))
                                .bg(rgb(SURFACE))
                                .occlude()
                                .child(self.continue_watching.clone()),
                        )
                    })
                    .when(self.show_queue, |this| this.child(self.queue_panel()))
                    .when(self.show_library, |this| {
                        this.child(self.library_panel(menu_height))
                    })
                    .when(self.show_track_menu, |this| {
                        this.child(
                            div()
                                .absolute()
                                .top(px(52.0))
                                .right(px(16.0))
                                .occlude()
                                .child(self.track_menu.clone()),
                        )
                    })
                    .when(self.palette.read(cx).is_open(), |this| {
                        this.child(
                            div()
                                .absolute()
                                .inset_0()
                                .bg(rgba(0x00000080))
                                .flex()
                                .justify_center()
                                .pt(px(72.0))
                                .child(
                                    div()
                                        .w(px(620.0))
                                        .max_h(relative(0.72))
                                        .occlude()
                                        .child(self.palette.clone()),
                                ),
                        )
                    })
                    .when(self.show_sources, |this| {
                        this.child(centered_modal(self.sources_view.clone(), 760.0, 0.82))
                    })
                    .when(self.show_metadata, |this| {
                        this.child(centered_modal(self.metadata_view.clone(), 900.0, 0.88))
                    })
                    .when(self.show_providers, |this| {
                        this.child(centered_modal(self.provider_view.clone(), 720.0, 0.82))
                    })
                    .when(self.show_collections, |this| {
                        this.child(centered_modal(self.collections_view.clone(), 900.0, 0.86))
                    })
                    .when(self.show_smart_rules, |this| {
                        this.child(centered_modal(self.smart_rules_view.clone(), 760.0, 0.86))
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
                    .when(self.show_open_dialog, |this| {
                        this.child(centered_modal(self.open_dialog_view.clone(), 620.0, 0.86))
                    })
                    .when(self.show_magnet, |this| {
                        this.child(centered_modal(self.magnet_view.clone(), 460.0, 0.86))
                    })
                    .when(self.resume_prompt.is_some(), |this| {
                        this.child(self.resume_modal(cx))
                    })
                    .when(self.show_smb_browser, |this| {
                        this.child(centered_modal(self.smb_browser_view.clone(), 860.0, 0.84))
                    })
                    .when(self.show_upnp_browser, |this| {
                        this.child(centered_modal(self.upnp_browser_view.clone(), 860.0, 0.84))
                    })
                    .when(self.show_playlist_save, |this| {
                        this.child(centered_modal(self.playlist_save_view.clone(), 720.0, 0.72))
                    })
                    .when(self.show_health, |this| {
                        this.child(centered_modal(self.health_view.clone(), 860.0, 0.84))
                    })
                    .when(self.show_keybindings, |this| {
                        this.child(centered_modal(self.keybindings_view.clone(), 860.0, 0.84))
                    })
                    .when(self.show_auth, |this| {
                        this.child(centered_modal(self.auth_view.clone(), 560.0, 0.48))
                    })
                    .when(self.show_mini, |this| {
                        this.child(centered_modal(self.mini_view.clone(), 420.0, 0.36))
                    })
                    .when(self.show_update_banner, |this| {
                        this.child(centered_modal(self.update_banner_view.clone(), 720.0, 0.40))
                    })
                    .when(self.show_first_run, |this| {
                        this.child(centered_modal(self.first_run_view.clone(), 860.0, 0.86))
                    })
                    .when(self.show_settings, |this| {
                        this.child(self.settings_modal(cx))
                    })
                    .when(self.show_help, |this| this.child(self.help_modal(cx)))
                    .when(self.show_media_info, |this| {
                        this.child(self.media_info_modal(cx))
                    })
                    .when(self.show_media_tools, |this| {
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
                                        .w(px(880.0))
                                        .h(relative(0.82))
                                        .bg(rgb(SURFACE))
                                        .border_1()
                                        .border_color(rgb(BORDER))
                                        .rounded_lg()
                                        .overflow_hidden()
                                        .occlude()
                                        .child(self.media_tools.clone()),
                                ),
                        )
                    })
                    .when(self.show_error_dialog, |this| {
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
                                        .w(px(480.0))
                                        .max_h(relative(0.82))
                                        .overflow_hidden()
                                        .occlude()
                                        .child(self.error_dialog.clone()),
                                ),
                        )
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
                    .when_some(self.fallback_prompt.clone(), |this, _| {
                        this.child(self.fallback_modal(cx))
                    })
                    .child(self.osd.clone()),
            )
            .when(!fullscreen, |this| this.child(self.menu_bar(cx)))
    }
}

pub fn run() {
    crate::diag::init();
    crate::runtime::prepend_bundled_tools_to_path();

    // Keep the guard bound outside the launch closure so it stays alive until
    // `Application::run` returns. Hand off argv instead of starting a second player.
    let guard = match single_instance::acquire("nova-player") {
        Ok(Instance::AlreadyRunning { window }) => {
            let args: Vec<String> = std::env::args().skip(1).collect();
            match desktop_core::parse_argv(&args) {
                Ok(requests) => match desktop_core::encode_handoff(&requests) {
                    Ok(wire) => {
                        if let Err(err) = crate::win32::send_open_handoff(window, &wire) {
                            crate::diag::warn(format_args!("open handoff failed: {err}"));
                        }
                    }
                    Err(err) => crate::diag::warn(format_args!("open handoff encode: {err}")),
                },
                Err(err) => crate::diag::warn(format_args!("startup argv: {err}")),
            }
            return;
        }
        Ok(Instance::AlreadyStarting) => {
            crate::diag::warn(format_args!(
                "another Nova process is still starting; no second primary was opened"
            ));
            return;
        }
        Ok(Instance::First(guard)) => Some(guard),
        Err(err) => {
            crate::diag::warn(format_args!(
                "single-instance check failed, continuing as primary: {err}"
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
        let bounds = if window_state.main.normal_bounds.is_some() {
            // Restore the user's own placement; the OS owns the window once open.
            let restored = window_state
                .restore_main(&crate::win32::monitor_infos(), crate::win32::system_scale());
            let (x, y, w, h) = restored.bounds.to_logical(restored.dpi_scale);
            let rect = Bounds {
                origin: point(px(x), px(y)),
                size: size(px(w), px(h)),
            };
            match restored.display_state {
                DisplayState::Normal => WindowBounds::Windowed(rect),
                DisplayState::Maximized => WindowBounds::Maximized(rect),
                DisplayState::Fullscreen => WindowBounds::Fullscreen(rect),
            }
        } else {
            // No saved placement: let Windows choose the monitor and position.
            WindowBounds::centered(size(px(1280.0), px(760.0)), cx)
        };
        let settings_for_view = settings;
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
            let view =
                cx.new(|cx| GpuiPlayer::new(cx, settings_for_view.clone(), window_state.clone()));
            let focus = view.read(cx).focus.clone();
            window.focus(&focus);
            view
        })
        .unwrap();
        cx.activate(true);
    });
    drop(guard);
}

#[cfg(test)]
mod label_tests {
    use super::entry_label;
    use std::path::Path;

    #[test]
    fn smb_labels_redact_credentials_and_paths() {
        for (source, expected) in [
            (
                "smb://alice:secret@Server/Share/Private/Movie.mkv",
                "smb://Server/…",
            ),
            (r"\\Server\Share\Private\Movie.mkv", r"\\Server\…"),
            (r"\\alice:secret@server\share\Movie.mkv", r"\\server\…"),
        ] {
            let label = entry_label(Path::new(source));
            assert_eq!(label, expected, "{source}");
            assert!(!label.contains("alice") && !label.contains("secret"));
            assert!(!label.contains("Private") && !label.contains("Movie.mkv"));
        }
    }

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
mod source_tests {
    use super::{persisted_playlist, session_entry_available};
    use std::path::PathBuf;

    #[test]
    fn every_remote_protocol_is_available_without_a_local_file() {
        for source in [
            "https://example.test/a.mp4?token=secret",
            "webdav://example.test/a.mp4",
            "ftp://example.test/a.mp4",
            "rtsp://example.test/live",
            "smb://server/share/a.mp4",
            r"\\server\share\a.mp4",
        ] {
            assert!(session_entry_available(&PathBuf::from(source)), "{source}");
        }
        assert!(!session_entry_available(&PathBuf::from("missing.mp4")));
    }

    #[test]
    fn session_persistence_omits_secret_urls_and_remaps_the_index() {
        let playlist = vec![
            PathBuf::from("local.mp4"),
            PathBuf::from("https://alice:secret@example.test/private?token=secret"),
            PathBuf::from("smb://alice:secret@server/share/private"),
            PathBuf::from("https://example.test/public.mp4"),
        ];
        let (saved, index) = persisted_playlist(&playlist, 3);
        assert_eq!(saved, ["local.mp4", "https://example.test/public.mp4"]);
        assert_eq!(index, 1);
    }
}

#[cfg(test)]
mod integration_routing_tests {
    use super::*;

    #[test]
    fn tray_menu_exposes_the_mini_mode_switch() {
        let mut mini = MiniPlayer::default();
        let menu = mini_tray_menu(&mini);
        let switch = menu
            .iter()
            .find(|item| item.action == MiniAction::ShowMini)
            .unwrap();
        assert_eq!(switch.label, "Switch to mini mode");
        assert!(switch.enabled);
        assert!(!switch.checked);
        assert_eq!(
            menu.iter()
                .filter(|item| item.action == MiniAction::ShowMini)
                .count(),
            1
        );

        mini.to_mini();
        let switch = mini_tray_menu(&mini)
            .into_iter()
            .find(|item| item.action == MiniAction::ShowMini)
            .unwrap();
        assert!(!switch.enabled);
        assert!(switch.checked);
        assert_eq!(
            win32_tray::action_for_command(win32_tray::command_id(MiniAction::ShowMini)),
            Some(MiniAction::ShowMini)
        );
    }

    #[test]
    fn smtc_commands_route_to_existing_actions_or_seek() {
        assert_eq!(
            smtc_media_action(MediaCommand::PlayPause),
            Some(MediaAction::PlayPause)
        );
        assert_eq!(
            smtc_media_action(MediaCommand::Next),
            Some(MediaAction::Next)
        );
        assert_eq!(
            smtc_media_action(MediaCommand::Mute),
            Some(MediaAction::Mute)
        );
        for unsupported in [
            MediaCommand::SeekForward,
            MediaCommand::SeekBack,
            MediaCommand::Fullscreen,
        ] {
            assert_eq!(smtc_media_action(unsupported), None);
        }
    }

    #[test]
    fn window_bounds_map_to_persisted_display_state() {
        let bounds = Bounds {
            origin: point(px(0.0), px(0.0)),
            size: size(px(1280.0), px(760.0)),
        };
        assert_eq!(
            display_state_for_bounds(WindowBounds::Windowed(bounds)),
            DisplayState::Normal
        );
        assert_eq!(
            display_state_for_bounds(WindowBounds::Maximized(bounds)),
            DisplayState::Maximized
        );
        assert_eq!(
            display_state_for_bounds(WindowBounds::Fullscreen(bounds)),
            DisplayState::Fullscreen
        );
    }
}

#[cfg(test)]
mod menu_tests {
    use super::{hover_switch, restore_index, video_rect, MenuId};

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
    fn video_rectangle_is_aspect_fit_and_centred() {
        let (x, y, w, h) = video_rect(800.0, 300.0, Some((1920, 1080)));
        assert!((w - 533.333).abs() < 0.1, "width {w}");
        assert!((h - 300.0).abs() < 0.1, "height {h}");
        assert!((x - 133.333).abs() < 0.1, "x {x}");
        assert!(y.abs() < 0.1, "y {y}");
        let (x, y, w, h) = video_rect(800.0, 300.0, None);
        assert_eq!((x, y, w, h), (0.0, 0.0, 800.0, 300.0));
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

#[cfg(test)]
mod library_host_tests {
    use super::*;

    #[test]
    fn library_events_map_to_host_actions() {
        let movie = PathBuf::from("C:/Media/Movie.mkv");
        assert_eq!(
            library_event_action(LibraryEvent::Play(vec![movie.clone()]), false),
            LibraryHostAction::Play(vec![movie.clone()])
        );
        assert_eq!(
            library_event_action(LibraryEvent::Scan(movie.clone()), false),
            LibraryHostAction::Scan(movie.clone())
        );
        assert_eq!(
            library_event_action(LibraryEvent::CancelScan, false),
            LibraryHostAction::Cancel
        );
        assert_eq!(
            library_event_action(LibraryEvent::ToggleWatched(vec![movie.clone()]), true),
            LibraryHostAction::SetWatched(vec![movie.clone()], true)
        );
        assert_eq!(
            library_event_action(LibraryEvent::Reveal(movie.clone()), false),
            LibraryHostAction::Reveal(movie.clone())
        );
        assert_eq!(
            library_event_action(LibraryEvent::Remove(vec![movie]), false),
            LibraryHostAction::Hide(vec![PathBuf::from("C:/Media/Movie.mkv")])
        );
        assert_eq!(
            library_event_action(LibraryEvent::RefreshMetadata(vec![]), false),
            LibraryHostAction::Unavailable("metadata providers are not connected")
        );
        assert_eq!(
            library_event_action(LibraryEvent::Match(vec![]), false),
            LibraryHostAction::Unavailable("metadata matching is not connected")
        );
        assert_eq!(
            library_event_action(LibraryEvent::ManageSources, false),
            LibraryHostAction::ManageSources
        );
        assert_eq!(
            library_event_action(LibraryEvent::Close, false),
            LibraryHostAction::Close
        );
    }
}

#[cfg(test)]
mod overlay_routing_tests {
    use super::{remove_queue_indices, reorder_by_indices, reorder_queue};

    #[test]
    fn removing_rows_keeps_the_current_item_when_it_survives() {
        let (queue, current) = remove_queue_indices(vec!["a", "b", "c", "d"], 2, &[0, 3]);
        assert_eq!(queue, ["b", "c"]);
        assert_eq!(current, 1);

        let (queue, current) = remove_queue_indices(vec!["a", "b", "c", "d"], 2, &[2, 2]);
        assert_eq!(queue, ["a", "b", "d"]);
        assert_eq!(current, 2);
    }

    #[test]
    fn reorder_and_sort_preserve_every_item() {
        let mut queue = vec!["a", "b", "c"];
        assert!(reorder_queue(&mut queue, 0, 2));
        assert_eq!(queue, ["b", "c", "a"]);
        assert!(!reorder_queue(&mut queue, 0, 9));
        assert_eq!(reorder_by_indices(&queue, &[2, 0, 1]), ["a", "b", "c"]);
    }
}

#[cfg(test)]
mod shell_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn duplicate_explorer_drops_are_suppressed() {
        let paths = vec![PathBuf::from(r"C:\Media\A.mkv")];
        let now = Instant::now();
        let first = fresh_drop(None, paths.clone(), now);
        assert_eq!(first, Some(paths.clone()));
        let cached = Some((paths.clone(), now - Duration::from_millis(100)));
        assert_eq!(fresh_drop(cached.clone(), paths.clone(), now), None);
        assert_eq!(
            fresh_drop(cached, paths, now + Duration::from_millis(800)),
            Some(vec![PathBuf::from(r"C:\Media\A.mkv")])
        );
    }

    #[test]
    fn source_persistence_excludes_hidden_and_disabled_roots() {
        let mut sources = SourceList::new();
        let keep = PathBuf::from(r"C:\Media\Keep");
        let disabled = PathBuf::from(r"C:\Media\Paused");
        let hidden = PathBuf::from(r"C:\Media\Gone");
        let keep_id = sources
            .add(SourceDraft {
                path: keep.clone(),
                name: "Keep".into(),
                ..SourceDraft::default()
            })
            .unwrap();
        let disabled_id = sources
            .add(SourceDraft {
                path: disabled.clone(),
                name: "Paused".into(),
                ..SourceDraft::default()
            })
            .unwrap();
        let hidden_id = sources
            .add(SourceDraft {
                path: hidden,
                name: "Gone".into(),
                ..SourceDraft::default()
            })
            .unwrap();
        sources.set_enabled(disabled_id, false).unwrap();
        sources.remove(hidden_id);
        assert_eq!(persisted_source_paths(&sources), vec![keep.clone()]);
        sources.set_enabled(keep_id, false).unwrap();
        assert!(persisted_source_paths(&sources).is_empty());
        sources.set_enabled(disabled_id, true).unwrap();
        assert_eq!(persisted_source_paths(&sources), vec![disabled]);
    }

    #[test]
    fn resolve_queue_paths_expands_directories_and_playlists() {
        let dir = std::env::temp_dir().join(format!(
            "nova-resolve-queue-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create dir");
        let media = dir.join("track.mp3");
        std::fs::write(&media, b"").expect("media");
        let nested = dir.join("nested");
        std::fs::create_dir(&nested).expect("nested");
        let nested_media = nested.join("inner.flac");
        std::fs::write(&nested_media, b"").expect("nested media");
        let playlist = dir.join("list.m3u");
        std::fs::write(
            &playlist,
            "#EXTM3U\ntrack.mp3\nhttps://example.test/stream.m3u8\n",
        )
        .expect("playlist");

        let resolved = resolve_queue_paths(vec![dir.clone(), playlist.clone()]);
        assert!(resolved.iter().any(|p| p == &media));
        assert!(!resolved.iter().any(|p| p == &nested_media));
        assert!(resolved
            .iter()
            .any(|p| p.to_string_lossy() == "https://example.test/stream.m3u8"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn smart_preview_counts_keep_evaluator_totals() {
        let preview = smart_playlists::Preview {
            total: 12,
            matched: 7,
            returned: 5,
            per_rule: Vec::new(),
        };
        assert_eq!(
            preview_counts(&preview),
            PreviewCounts {
                total: 12,
                matched: 7,
                returned: 5,
            }
        );
    }

    #[test]
    fn repeat_policy_keeps_held_actions_and_hotkeys_fresh() {
        assert!(!repeat_policy(MediaAction::Hotkey(0x104), true));
        assert!(!repeat_policy(MediaAction::VolumeUp, true));
        assert!(!repeat_policy(MediaAction::VolumeDown, true));
        assert!(repeat_policy(MediaAction::PlayPause, true));
        assert!(repeat_policy(MediaAction::Next, true));
        assert!(!repeat_policy(MediaAction::PlayPause, false));
    }

    #[test]
    fn window_messages_route_to_player_actions() {
        let requests = desktop_core::parse_argv([r"C:\Media\clip.mkv"]).unwrap();
        assert_eq!(
            route_shell_message(WindowMessage::Open(requests.clone())),
            Some(ShellRoute::OpenRequests(requests))
        );
        assert_eq!(
            route_shell_message(WindowMessage::DropFiles(vec![PathBuf::from("a.mp4")])),
            Some(ShellRoute::OpenPaths(vec![PathBuf::from("a.mp4")]))
        );
        assert_eq!(
            route_shell_message(WindowMessage::Media(MediaAction::Next)),
            Some(ShellRoute::Media(MediaAction::Next))
        );
        assert_eq!(route_shell_message(WindowMessage::Open(vec![])), None);
        assert_eq!(route_shell_message(WindowMessage::DropFiles(vec![])), None);
    }

    #[test]
    fn open_requests_convert_to_existing_queue_entries() {
        let requests = desktop_core::parse_argv([
            r"C:\Media\clip.mkv",
            "magnet:?xt=urn:btih:abc",
            "https://example.test/v.mp4",
        ])
        .unwrap();
        assert_eq!(
            open_requests_to_paths(&requests),
            vec![
                PathBuf::from(r"C:\Media\clip.mkv"),
                PathBuf::from("magnet:?xt=urn:btih:abc"),
                PathBuf::from("https://example.test/v.mp4"),
            ]
        );
    }

    #[test]
    fn repeated_discrete_media_actions_are_gated() {
        let now = Instant::now();
        let action = MediaAction::PlayPause;
        assert!(!is_repeat_action(None, action, now));
        assert!(is_repeat_action(
            Some((action, now - Duration::from_millis(50))),
            action,
            now
        ));
        assert!(!is_repeat_action(
            Some((action, now - Duration::from_millis(400))),
            action,
            now
        ));
        // A different command is always a fresh press.
        assert!(!is_repeat_action(
            Some((MediaAction::Next, now)),
            action,
            now
        ));
    }
}

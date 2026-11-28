//! Decoupled UI state machine for opening HTTP(S) media through yt-dlp.
//!
//! Embed with `begin_url_input`, then call `show(ctx)` once per frame. Process
//! work runs on worker threads; this module never couples to app/settings/theme.

use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use egui::{Align, Context, Key, Layout, Modal, Ui, ViewportCommand};
use serde::{Deserialize, Serialize};

use crate::settings::BackendKind;
use crate::ytdlp::{
    mpv_playback_args, prepare_url_prompt, resolve_stream_cancellable, CancelToken, Quality,
    QualityChoice, QualityPrompt, ResolvedStream, YtdlpConfig,
};

const REPAINT_INTERVAL: Duration = Duration::from_millis(50);
const DEFAULT_DIALOG_WIDTH: f32 = 560.0;
const MIN_DIALOG_WIDTH: f32 = 320.0;
const MAX_DIALOG_WIDTH: f32 = 1200.0;
const MAX_TITLE_CHARS: usize = 80;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UrlUiConfig {
    /// Resolve `Auto` to `Native` or `Mpv` before starting URL playback.
    pub backend: BackendKind,
    pub ytdlp_path: String,
    pub cookies_from_browser: Option<String>,
    pub extra_args: Vec<String>,
    /// Last confirmed height, used only to preselect the next mandatory prompt.
    pub preferred_height: Option<u32>,
    pub max_dialog_width: f32,
}

impl Default for UrlUiConfig {
    fn default() -> Self {
        Self {
            backend: BackendKind::Auto,
            ytdlp_path: String::new(),
            cookies_from_browser: None,
            extra_args: Vec::new(),
            preferred_height: None,
            max_dialog_width: DEFAULT_DIALOG_WIDTH,
        }
    }
}

impl UrlUiConfig {
    fn ytdlp_config(&self) -> YtdlpConfig {
        YtdlpConfig {
            enabled: true,
            path: self.ytdlp_path.clone(),
            quality: Quality::Best,
            cookies_from_browser: self.cookies_from_browser.clone(),
            extra_args: self.extra_args.clone(),
        }
    }
}

/// Everything the app needs to start playback after the mandatory choice.
#[derive(Clone, PartialEq)]
pub struct UrlPlaybackRequest {
    pub backend: BackendKind,
    pub url: String,
    /// Native only. mpv/yt-dlp resolves headers internally.
    pub http_headers: Option<Vec<(String, String)>>,
    /// Path-free exact mpv options; append after user options and before `--`.
    pub mpv_args: Vec<String>,
    pub audio_only: bool,
    pub title: String,
    pub duration: Option<f64>,
    pub format_id: String,
    pub height: Option<u32>,
    pub resolution: String,
}

impl std::fmt::Debug for UrlPlaybackRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UrlPlaybackRequest")
            .field("backend", &self.backend)
            .field("url", &self.url)
            .field("http_headers", &self.http_headers.as_ref().map(Vec::len))
            .field("mpv_args", &self.mpv_args)
            .field("audio_only", &self.audio_only)
            .field("title", &self.title)
            .field("duration", &self.duration)
            .field("format_id", &self.format_id)
            .field("height", &self.height)
            .field("resolution", &self.resolution)
            .finish()
    }
}

#[derive(Debug)]
pub enum UrlAction {
    Play(UrlPlaybackRequest),
    Cancelled,
}

#[derive(Clone, Debug)]
enum State {
    Idle,
    UrlInput {
        value: String,
        error: Option<String>,
        focus_pending: bool,
    },
    Loading {
        url: String,
        backend: BackendKind,
        focus_pending: bool,
    },
    Quality {
        prompt: QualityPrompt,
        selected: usize,
        backend: BackendKind,
        focus_pending: bool,
    },
    Preparing {
        url: String,
        choice: QualityChoice,
        backend: BackendKind,
        focus_pending: bool,
    },
    Error {
        message: String,
        retry_url: String,
        backend: BackendKind,
        focus_pending: bool,
    },
}

impl State {
    fn is_busy(&self) -> bool {
        matches!(self, Self::Loading { .. } | Self::Preparing { .. })
    }

    fn retry_target(&self) -> Option<(&str, BackendKind)> {
        match self {
            Self::Loading { url, backend, .. }
            | Self::Error {
                retry_url: url,
                backend,
                ..
            } => Some((url, *backend)),
            Self::Preparing { url, backend, .. } => Some((url, *backend)),
            Self::Idle | Self::UrlInput { .. } | Self::Quality { .. } => None,
        }
    }
}

enum WorkerMessage {
    Metadata {
        generation: u64,
        url: String,
        result: Result<QualityPrompt, String>,
    },
    Resolved {
        generation: u64,
        url: String,
        choice: Box<QualityChoice>,
        result: Result<ResolvedStream, String>,
    },
}

impl WorkerMessage {
    fn generation(&self) -> u64 {
        match self {
            Self::Metadata { generation, .. } | Self::Resolved { generation, .. } => *generation,
        }
    }
}

/// Self-contained URL dialog, metadata worker, quality prompt, and preparation
/// state. Construct once, update its config when settings change, and call
/// [`Self::show`] once per egui frame.
pub struct UrlUi {
    config: UrlUiConfig,
    state: State,
    generation: u64,
    worker_rx: Option<Receiver<WorkerMessage>>,
    worker_cancel: Option<CancelToken>,
    focus_guard: Arc<Mutex<Option<(egui::ViewportId, egui::Id)>>>,
    focus_guard_installed: bool,
}

impl Default for UrlUi {
    fn default() -> Self {
        Self::new(UrlUiConfig::default())
    }
}

impl Drop for UrlUi {
    fn drop(&mut self) {
        if let Some(token) = self.worker_cancel.take() {
            token.cancel();
        }
        self.set_focus_guard(None);
    }
}

impl UrlUi {
    pub fn new(config: UrlUiConfig) -> Self {
        Self {
            config,
            state: State::Idle,
            generation: 0,
            worker_rx: None,
            worker_cancel: None,
            focus_guard: Arc::new(Mutex::new(None)),
            focus_guard_installed: false,
        }
    }

    pub fn set_config(&mut self, config: UrlUiConfig) {
        self.config = config;
    }

    pub fn config(&self) -> &UrlUiConfig {
        &self.config
    }

    pub fn is_active(&self) -> bool {
        !matches!(self.state, State::Idle)
    }

    /// Open the in-app URL entry dialog. Busy flows are left untouched.
    pub fn begin_url_input(&mut self) {
        if self.is_active() {
            return;
        }
        self.finish_flow();
        self.state = State::UrlInput {
            value: String::new(),
            error: None,
            focus_pending: true,
        };
    }

    /// Start metadata discovery for `url`. Returns false when another flow is
    /// active. Invalid input opens the URL dialog with an actionable message.
    pub fn begin(&mut self, url: &str) -> bool {
        if self.is_active() {
            return false;
        }
        let url = match validated_url(url) {
            Ok(url) => url,
            Err(error) => {
                self.finish_flow();
                self.state = State::UrlInput {
                    value: url.to_owned(),
                    error: Some(error),
                    focus_pending: true,
                };
                return false;
            }
        };
        self.begin_with_backend(&url, self.config.backend);
        true
    }

    /// Cancel entry/loading/prompt/preparation and emit one action. Pending
    /// yt-dlp work receives its cancellation token; stale results are ignored.
    pub fn cancel(&mut self) -> Option<UrlAction> {
        if matches!(self.state, State::Idle) {
            return None;
        }
        Some(self.cancel_active_flow())
    }

    fn cancel_active_flow(&mut self) -> UrlAction {
        self.finish_flow();
        self.set_focus_guard(None);
        UrlAction::Cancelled
    }

    /// Poll worker messages and render the current centered modal. This is the
    /// only per-frame integration call and never blocks on a worker.
    pub fn show(&mut self, ctx: &Context) -> Option<UrlAction> {
        self.install_focus_guard(ctx);
        let mut action = self.poll_worker(ctx);
        if action.is_none() {
            let state = std::mem::replace(&mut self.state, State::Idle);
            let (next, rendered_action) = self.render_state(ctx, state);
            self.state = next;
            action = rendered_action;
        }
        self.update_focus_guard(ctx);
        action
    }

    fn install_focus_guard(&mut self, ctx: &Context) {
        if self.focus_guard_installed {
            return;
        }
        let guard = self.focus_guard.clone();
        ctx.on_begin_pass(
            "nova_url_ui_focus",
            Arc::new(move |ui: &mut Ui| {
                let Ok(guard) = guard.lock() else {
                    return;
                };
                let Some((viewport, id)) = *guard else {
                    return;
                };
                if ui.ctx().viewport_id() != viewport {
                    return;
                }
                // App shortcuts run before `show`; egui also drops focus on Escape.
                if ui.ctx().memory(|mem| mem.focused().is_none()) {
                    ui.ctx().memory_mut(|mem| mem.request_focus(id));
                }
            }),
        );
        self.focus_guard_installed = true;
    }

    fn update_focus_guard(&mut self, ctx: &Context) {
        let previous = *self
            .focus_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let focus = if self.is_active() {
            ctx.memory(|mem| mem.focused())
                .or_else(|| {
                    previous
                        .filter(|(viewport, _)| *viewport == ctx.viewport_id())
                        .map(|(_, id)| id)
                })
                .map(|id| (ctx.viewport_id(), id))
        } else {
            if let Some(id) = ctx.memory(|mem| mem.focused()) {
                ctx.memory_mut(|mem| mem.surrender_focus(id));
            }
            None
        };
        self.set_focus_guard(focus);
    }

    fn set_focus_guard(&self, focus: Option<(egui::ViewportId, egui::Id)>) {
        *self
            .focus_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = focus;
    }

    fn begin_with_backend(&mut self, url: &str, backend: BackendKind) {
        self.finish_flow();
        if backend == BackendKind::Auto {
            self.state = State::Error {
                message: "The backend is still set to Auto. Cancel, choose mpv or Native in Settings, then try again.".into(),
                retry_url: url.to_owned(),
                backend,
                focus_pending: true,
            };
            return;
        }
        let generation = self.generation;
        let cancel = CancelToken::new();
        let config = self.config.ytdlp_config();
        let worker_url = url.to_owned();
        let (tx, rx) = mpsc::channel();
        let worker_cancel = cancel.clone();
        let worker = thread::Builder::new()
            .name("nova-url-ui-metadata".into())
            .spawn(move || {
                let result = prepare_url_prompt(&worker_url, &config, backend, &worker_cancel);
                let _ = tx.send(WorkerMessage::Metadata {
                    generation,
                    url: worker_url,
                    result,
                });
            });
        match worker {
            Ok(_) => {
                self.worker_rx = Some(rx);
                self.worker_cancel = Some(cancel);
                self.state = State::Loading {
                    url: url.to_owned(),
                    backend,
                    focus_pending: true,
                };
            }
            Err(error) => {
                self.state = State::Error {
                    message: format!("Could not start metadata worker: {error}"),
                    retry_url: url.to_owned(),
                    backend,
                    focus_pending: true,
                }
            }
        }
    }

    fn start_preparation(
        &mut self,
        url: &str,
        choice: QualityChoice,
        backend: BackendKind,
    ) -> Option<UrlAction> {
        if !choice.is_audio_only() {
            self.config.preferred_height = choice.height.filter(|height| *height > 0);
        }
        if backend == BackendKind::Mpv {
            let request = match mpv_request(url, &choice, backend) {
                Ok(request) => request,
                Err(error) => {
                    self.state = State::Error {
                        message: format!("Could not prepare the selected quality: {error}"),
                        retry_url: url.to_owned(),
                        backend,
                        focus_pending: true,
                    };
                    return None;
                }
            };
            self.finish_flow();
            self.set_focus_guard(None);
            return Some(UrlAction::Play(request));
        }

        self.finish_flow();
        let generation = self.generation;
        let cancel = CancelToken::new();
        let config = self.config.ytdlp_config();
        let worker_url = url.to_owned();
        let worker_choice = choice.clone();
        let (tx, rx) = mpsc::channel();
        let worker_cancel = cancel.clone();
        let worker = thread::Builder::new()
            .name("nova-url-ui-resolve".into())
            .spawn(move || {
                let result = resolve_stream_cancellable(
                    &worker_url,
                    &worker_choice,
                    &config,
                    &worker_cancel,
                );
                let _ = tx.send(WorkerMessage::Resolved {
                    generation,
                    url: worker_url,
                    choice: Box::new(worker_choice),
                    result,
                });
            });
        match worker {
            Ok(_) => {
                self.worker_rx = Some(rx);
                self.worker_cancel = Some(cancel);
                self.state = State::Preparing {
                    url: url.to_owned(),
                    choice,
                    backend,
                    focus_pending: true,
                };
                None
            }
            Err(error) => {
                self.state = State::Error {
                    message: format!("Could not start stream resolver: {error}"),
                    retry_url: url.to_owned(),
                    backend,
                    focus_pending: true,
                };
                None
            }
        }
    }

    fn poll_worker(&mut self, ctx: &Context) -> Option<UrlAction> {
        while let Some(receiver) = &self.worker_rx {
            let message = receiver.try_recv();
            match message {
                Ok(message) => {
                    if let Some(action) = self.accept_worker_message(message) {
                        return Some(action);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.worker_rx = None;
                    self.worker_cancel = None;
                    if let Some((url, backend)) = self.state.retry_target() {
                        self.state = State::Error {
                            message:
                                "The stream worker stopped before returning a result. Retry or Cancel."
                                    .into(),
                            retry_url: url.to_owned(),
                            backend,
                            focus_pending: true,
                        };
                    }
                    break;
                }
            }
        }
        if self.needs_worker_repaint() {
            ctx.request_repaint_after(REPAINT_INTERVAL);
        }
        None
    }

    fn needs_worker_repaint(&self) -> bool {
        self.state.is_busy() && self.worker_rx.is_some()
    }

    fn accept_worker_message(&mut self, message: WorkerMessage) -> Option<UrlAction> {
        if message.generation() != self.generation
            || self
                .worker_cancel
                .as_ref()
                .is_some_and(CancelToken::is_cancelled)
        {
            return None;
        }
        match message {
            WorkerMessage::Metadata {
                generation: _,
                url,
                result,
            } => {
                let State::Loading {
                    url: expected_url,
                    backend,
                    ..
                } = &self.state
                else {
                    return None;
                };
                if url != *expected_url {
                    return None;
                }
                match result {
                    Ok(prompt) if prompt.url != url => self.set_error(
                        "yt-dlp returned metadata for a different URL. Retry or Cancel.".into(),
                        &url,
                        *backend,
                    ),
                    Ok(prompt) => {
                        self.worker_rx = None;
                        self.worker_cancel = None;
                        self.state = quality_state(prompt, self.config.preferred_height, *backend);
                    }
                    Err(error) => self.set_error(
                        format!("Could not fetch stream information. {error}"),
                        &url,
                        *backend,
                    ),
                }
            }
            WorkerMessage::Resolved {
                generation: _,
                url,
                choice,
                result,
            } => {
                let State::Preparing {
                    url: expected_url,
                    choice: expected_choice,
                    backend,
                    ..
                } = &self.state
                else {
                    return None;
                };
                if url != *expected_url || choice.as_ref() != expected_choice {
                    return None;
                }
                match result {
                    Ok(stream) => {
                        let request = native_request(*backend, stream);
                        self.finish_flow();
                        self.set_focus_guard(None);
                        return Some(UrlAction::Play(request));
                    }
                    Err(error) => self.set_error(
                        format!("Could not resolve the selected quality. {error}"),
                        &url,
                        *backend,
                    ),
                }
            }
        }
        None
    }

    fn set_error(&mut self, message: String, url: &str, backend: BackendKind) {
        self.worker_rx = None;
        self.worker_cancel = None;
        self.state = State::Error {
            message,
            retry_url: url.to_owned(),
            backend,
            focus_pending: true,
        };
    }

    fn finish_flow(&mut self) {
        if let Some(token) = self.worker_cancel.take() {
            token.cancel();
        }
        self.generation = self.generation.wrapping_add(1);
        self.worker_rx = None;
        self.state = State::Idle;
    }

    fn render_state(&mut self, ctx: &Context, state: State) -> (State, Option<UrlAction>) {
        match state {
            State::Idle => (State::Idle, None),
            State::UrlInput {
                mut value,
                mut error,
                focus_pending,
            } => {
                let mut submit = false;
                let mut cancel = false;
                let response = self.show_modal(ctx, "Open stream URL", |ui| {
                    ui.label("Paste an HTTP or HTTPS media-page URL.");
                    ui.add_space(4.0);
                    let text_response = ui.add(
                        egui::TextEdit::singleline(&mut value)
                            .hint_text("https://example.com/watch?v=…")
                            .desired_width(f32::INFINITY),
                    );
                    if focus_pending {
                        text_response.request_focus();
                    }
                    if ui.button("Paste").clicked() {
                        text_response.request_focus();
                        ui.ctx().send_viewport_cmd(ViewportCommand::RequestPaste);
                    }
                    if let Some(error) = &error {
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new(error).strong());
                    }
                    ui.add_space(8.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Open").clicked()
                            || (text_response.lost_focus()
                                && ui.input(|input| {
                                    input.key_pressed(Key::Enter) && !input.modifiers.any()
                                }))
                        {
                            submit = true;
                        }
                        if ui.button("Cancel").clicked() {
                            cancel = true;
                        }
                    });
                });
                if cancel || response.should_close() {
                    return (State::Idle, Some(self.cancel_active_flow()));
                }
                if submit {
                    match validated_url(&value) {
                        Ok(url) => {
                            self.begin_with_backend(&url, self.config.backend);
                            return (self.state.clone(), None);
                        }
                        Err(message) => {
                            error = Some(message);
                            return (
                                State::UrlInput {
                                    value,
                                    error,
                                    focus_pending: true,
                                },
                                None,
                            );
                        }
                    }
                }
                (
                    State::UrlInput {
                        value,
                        error,
                        focus_pending: false,
                    },
                    None,
                )
            }
            State::Loading {
                url,
                backend,
                focus_pending,
            } => {
                let mut cancel = false;
                let response = self.show_modal(ctx, "Stream information", |ui| {
                    ui.label(egui::RichText::new("Fetching stream info…").strong());
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Contacting yt-dlp and the media site.");
                    });
                    ui.add_space(12.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let cancel_response = ui.button("Cancel");
                        if focus_pending {
                            cancel_response.request_focus();
                        }
                        cancel = cancel_response.clicked();
                    });
                });
                if cancel || response.should_close() {
                    return (State::Idle, Some(self.cancel_active_flow()));
                }
                (
                    State::Loading {
                        url,
                        backend,
                        focus_pending: false,
                    },
                    None,
                )
            }
            State::Quality {
                prompt,
                mut selected,
                backend,
                mut focus_pending,
            } => {
                let mut confirm = false;
                let mut cancel = false;
                let response = self.show_modal(ctx, "Choose quality", |ui| {
                    ui.label(
                        egui::RichText::new(sanitize_display(
                            prompt.title.as_deref(),
                            MAX_TITLE_CHARS,
                        ))
                        .strong()
                        .size(16.0),
                    );
                    if let Some(uploader) = &prompt.uploader {
                        ui.label(format!(
                            "Uploader: {}",
                            sanitize_display(Some(uploader), MAX_TITLE_CHARS)
                        ));
                    } else {
                        ui.label("Uploader: Unknown");
                    }
                    ui.label(format!(
                        "Duration: {}",
                        format_duration(prompt.duration_secs)
                    ));
                    if prompt.is_live {
                        ui.label(egui::RichText::new("Live").strong());
                    }
                    ui.add_space(6.0);
                    egui::ScrollArea::vertical()
                        .max_height(240.0)
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 6.0;
                            for (index, choice) in prompt.choices.iter().enumerate() {
                                let mark = if selected == index { "[x]" } else { "[ ]" };
                                let label = format!("{mark}  {}", choice.label);
                                let choice_response = ui.selectable_label(selected == index, label);
                                if choice_response.clicked() {
                                    selected = index;
                                }
                                if focus_pending && selected == index {
                                    choice_response.request_focus();
                                    focus_pending = false;
                                }
                            }
                        });
                    ui.add_space(8.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        confirm |= ui
                            .add_enabled(
                                can_confirm_quality(&prompt, selected),
                                egui::Button::new("Confirm"),
                            )
                            .clicked();
                        let cancel_response = ui.button("Cancel");
                        if focus_pending {
                            cancel_response.request_focus();
                        }
                        if cancel_response.clicked() {
                            cancel = true;
                        }
                    });
                });
                if cancel || response.should_close() {
                    return (State::Idle, Some(self.cancel_active_flow()));
                }
                if confirm {
                    if let Some(choice) = prompt.choices.get(selected).cloned() {
                        let action = self.start_preparation(&prompt.url, choice, backend);
                        return (self.state.clone(), action);
                    }
                    self.set_error(
                        "The selected quality is no longer available. Retry or Cancel.".into(),
                        &prompt.url,
                        backend,
                    );
                    return (self.state.clone(), None);
                }
                (
                    State::Quality {
                        prompt,
                        selected,
                        backend,
                        focus_pending: false,
                    },
                    None,
                )
            }
            State::Preparing {
                url,
                choice,
                backend,
                focus_pending,
            } => {
                let mut cancel = false;
                let response = self.show_modal(ctx, "Preparing playback", |ui| {
                    ui.label(egui::RichText::new("Preparing stream…").strong());
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(format!("Selected: {}", choice.label));
                    });
                    ui.add_space(12.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let cancel_response = ui.button("Cancel");
                        if focus_pending {
                            cancel_response.request_focus();
                        }
                        cancel = cancel_response.clicked();
                    });
                });
                if cancel || response.should_close() {
                    return (State::Idle, Some(self.cancel_active_flow()));
                }
                (
                    State::Preparing {
                        url,
                        choice,
                        backend,
                        focus_pending: false,
                    },
                    None,
                )
            }
            State::Error {
                message,
                retry_url,
                backend,
                focus_pending,
            } => {
                let mut retry = false;
                let mut cancel = false;
                let response = self.show_modal(ctx, "Could not open stream", |ui| {
                    ui.label(sanitize_display(Some(&message), 1000));
                    ui.add_space(10.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let retry_response = ui.add_enabled(
                            can_retry(backend, &retry_url),
                            egui::Button::new("Retry"),
                        );
                        if focus_pending && retry_response.enabled() {
                            retry_response.request_focus();
                        }
                        retry |= retry_response.clicked();
                        let cancel_response = ui.button("Cancel");
                        if focus_pending && !retry_response.enabled() {
                            cancel_response.request_focus();
                        }
                        if cancel_response.clicked() {
                            cancel = true;
                        }
                    });
                });
                if cancel || response.should_close() {
                    return (State::Idle, Some(self.cancel_active_flow()));
                }
                if retry {
                    self.begin_with_backend(&retry_url, backend);
                    return (self.state.clone(), None);
                }
                (
                    State::Error {
                        message,
                        retry_url,
                        backend,
                        focus_pending: false,
                    },
                    None,
                )
            }
        }
    }

    fn show_modal<R>(
        &self,
        ctx: &Context,
        title: &str,
        content: impl FnOnce(&mut Ui) -> R,
    ) -> egui::ModalResponse<R> {
        let width = if self.config.max_dialog_width.is_finite() {
            self.config
                .max_dialog_width
                .clamp(MIN_DIALOG_WIDTH, MAX_DIALOG_WIDTH)
        } else {
            DEFAULT_DIALOG_WIDTH
        };
        Modal::new(egui::Id::unique("nova_url_ui_modal")).show(ctx, |ui| {
            ui.set_max_width(width);
            ui.label(egui::RichText::new(title).strong().size(16.0));
            ui.separator();
            ui.add_space(4.0);
            content(ui)
        })
    }
}

fn validated_url(input: &str) -> Result<String, String> {
    crate::ytdlp::normalize_url(input)
}

fn can_retry(backend: BackendKind, url: &str) -> bool {
    backend != BackendKind::Auto && validated_url(url).is_ok()
}

fn can_confirm_quality(prompt: &QualityPrompt, selected: usize) -> bool {
    prompt.choices.get(selected).is_some()
}

fn preselected_index(prompt: &QualityPrompt, preferred_height: Option<u32>) -> usize {
    if let Some(height) = preferred_height.filter(|height| *height > 0) {
        if let Some(index) = prompt.choices.iter().position(|choice| {
            choice.quality != Quality::Best
                && !choice.is_audio_only()
                && choice.height == Some(height)
        }) {
            return index;
        }
    }
    prompt
        .choices
        .iter()
        .position(|choice| choice.quality == Quality::Best)
        .unwrap_or(0)
}

fn quality_state(
    prompt: QualityPrompt,
    preferred_height: Option<u32>,
    backend: BackendKind,
) -> State {
    if prompt.choices.is_empty() {
        return State::Error {
            message: "yt-dlp returned no usable quality choices. Check that the site supports this backend, then Retry or Cancel.".into(),
            retry_url: prompt.url,
            backend,
            focus_pending: true,
        };
    }
    let selected = preselected_index(&prompt, preferred_height);
    State::Quality {
        prompt,
        selected,
        backend,
        focus_pending: true,
    }
}

fn mpv_request(
    url: &str,
    choice: &QualityChoice,
    backend: BackendKind,
) -> Result<UrlPlaybackRequest, String> {
    let format_id = choice.mpv_selector()?;
    Ok(UrlPlaybackRequest {
        backend,
        url: url.to_owned(),
        http_headers: None,
        mpv_args: mpv_playback_args(choice),
        audio_only: choice.is_audio_only(),
        title: choice.title.clone(),
        duration: choice.duration,
        format_id,
        height: choice.height,
        resolution: resolution_for_choice(choice),
    })
}

fn native_request(backend: BackendKind, stream: ResolvedStream) -> UrlPlaybackRequest {
    UrlPlaybackRequest {
        backend,
        url: stream.url,
        http_headers: stream.http_headers,
        mpv_args: Vec::new(),
        audio_only: stream.audio_only,
        title: stream.title,
        duration: stream.duration,
        format_id: stream.format_id,
        height: stream.height,
        resolution: stream.resolution,
    }
}

fn resolution_for_choice(choice: &QualityChoice) -> String {
    if choice.is_audio_only() {
        "Audio only".to_owned()
    } else {
        choice
            .height
            .map_or_else(|| "Video".to_owned(), |height| format!("{height}p"))
    }
}

fn sanitize_display(text: Option<&str>, max_chars: usize) -> String {
    let clean = crate::ytdlp::sanitize_title(text.unwrap_or(""));
    if clean.is_empty() {
        return "Untitled video".to_owned();
    }
    if max_chars <= 1 {
        return "…".to_owned();
    }
    let mut chars = clean.chars();
    let mut result: String = chars.by_ref().take(max_chars - 1).collect();
    if chars.next().is_some() {
        result.push('…');
    }
    result
}

fn format_duration(duration: Option<f64>) -> String {
    let Some(duration) = duration.filter(|duration| duration.is_finite() && *duration >= 0.0)
    else {
        return "--:--".to_owned();
    };
    let seconds = duration.floor() as u64;
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ytdlp::available_qualities;
    use serde_json::json;

    const URL: &str = "https://example.com/watch?v=abc";

    fn stream_for(choice: &QualityChoice) -> ResolvedStream {
        ResolvedStream {
            url: "https://media.example.com/resolved".to_owned(),
            http_headers: choice.http_headers.clone(),
            audio_only: choice.is_audio_only(),
            title: choice.title.clone(),
            duration: choice.duration,
            format_id: choice.native_selector().unwrap(),
            height: choice.height,
            resolution: resolution_for_choice(choice),
        }
    }

    fn prompt_for(backend: BackendKind) -> QualityPrompt {
        let info = crate::ytdlp::parse_metadata(
            &json!({
                "title": "Actual title",
                "duration": 125.75,
                "uploader": "Actual uploader",
                "formats": [
                    {
                        "format_id": "prog720", "height": 720, "width": 1280,
                        "vcodec": "h264", "acodec": "aac", "ext": "mp4",
                        "protocol": "https", "url": "https://media.example.com/prog720"
                    },
                    {
                        "format_id": "dash1080", "height": 1080, "width": 1920,
                        "vcodec": "h264", "acodec": "none", "ext": "mp4",
                        "protocol": "http_dash_segments", "url": "https://media.example.com/dash1080"
                    },
                    {
                        "format_id": "audio", "vcodec": "none", "acodec": "aac", "ext": "m4a",
                        "protocol": "https", "url": "https://media.example.com/audio"
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();
        let choices = available_qualities(&info, backend).unwrap();
        QualityPrompt {
            url: URL.to_owned(),
            title: Some(info.title),
            duration_secs: info.duration_secs,
            uploader: info.uploader,
            is_live: false,
            choices,
        }
    }

    #[test]
    fn url_input_validation_trims_and_rejects_non_http_urls() {
        assert_eq!(
            validated_url(" \nhttps://example.com/video\r\n").unwrap(),
            "https://example.com/video"
        );
        assert_eq!(
            validated_url("HTTP://localhost:8080/video").unwrap(),
            "HTTP://localhost:8080/video"
        );
        for input in [
            "",
            "video.mp4",
            "file:///tmp/video.mp4",
            "ftp://example.com/video.mp4",
            "https://example.com/a b",
            "https://example.com/a\nb",
            "https://user@example.com/video",
            "cmd.exe",
        ] {
            assert!(validated_url(input).is_err(), "should reject {input:?}");
        }
        assert!(validated_url("file:///tmp/video.mp4")
            .unwrap_err()
            .contains("single http:// or https:// media URL"));
    }

    #[test]
    fn invalid_begin_opens_input_and_busy_begin_is_ignored() {
        let mut ui = UrlUi::default();
        assert!(!ui.begin("file:///tmp/video.mp4"));
        let State::UrlInput {
            value,
            error,
            focus_pending,
        } = &ui.state
        else {
            panic!("expected URL input state");
        };
        assert_eq!(value, "file:///tmp/video.mp4");
        assert!(error.as_deref().unwrap().contains("not a local path"));
        assert!(*focus_pending);
        ui.state = State::Loading {
            url: URL.to_owned(),
            backend: BackendKind::Native,
            focus_pending: false,
        };
        assert!(!ui.begin(URL));
        assert!(matches!(ui.state, State::Loading { .. }));
    }

    #[test]
    fn preselection_uses_actual_height_then_best() {
        let prompt = prompt_for(BackendKind::Native);
        assert_eq!(preselected_index(&prompt, None), 0);
        assert_eq!(
            preselected_index(&prompt, Some(720)),
            1,
            "choices: {:?}",
            prompt.choices
        );
        assert_eq!(preselected_index(&prompt, Some(1440)), 0);
        assert_eq!(preselected_index(&prompt, Some(0)), 0);
    }

    #[test]
    fn audio_only_prompt_is_preserved_and_preselected() {
        let mut prompt = prompt_for(BackendKind::Native);
        prompt.choices.retain(QualityChoice::is_audio_only);
        let expected = prompt.choices.clone();
        let state = quality_state(prompt, Some(720), BackendKind::Native);
        let State::Quality {
            prompt, selected, ..
        } = state
        else {
            panic!("expected quality state");
        };
        assert_eq!(prompt.choices, expected);
        assert_eq!(selected, 0);
        assert!(prompt.choices[0].is_audio_only());
        assert!(can_confirm_quality(&prompt, selected));
        assert!(!can_confirm_quality(&prompt, prompt.choices.len()));
        assert!(!can_confirm_quality(&prompt, usize::MAX));
    }

    #[test]
    fn retry_is_available_only_for_a_valid_concrete_backend() {
        assert!(can_retry(BackendKind::Native, URL));
        assert!(can_retry(BackendKind::Mpv, URL));
        assert!(!can_retry(BackendKind::Auto, URL));
        assert!(!can_retry(BackendKind::Native, "file:///tmp/video.mp4"));
    }

    #[test]
    fn quality_choices_pass_through_without_inventing_dash_for_native() {
        let prompt = prompt_for(BackendKind::Native);
        let expected = prompt.choices.clone();
        let state = quality_state(prompt, Some(720), BackendKind::Native);
        let State::Quality {
            prompt, selected, ..
        } = state
        else {
            panic!("expected quality state");
        };
        assert_eq!(prompt.choices, expected);
        assert_eq!(selected, 1);
        assert!(prompt
            .choices
            .iter()
            .all(|choice| choice.quality != Quality::P1080));
        assert!(prompt
            .choices
            .iter()
            .any(|choice| choice.quality == Quality::AudioOnly));
    }

    #[test]
    fn mpv_request_uses_exact_args_and_audio_only_mapping() {
        let prompt = prompt_for(BackendKind::Mpv);
        let audio = prompt
            .choices
            .iter()
            .find(|choice| choice.is_audio_only())
            .unwrap();
        let request = mpv_request(URL, audio, BackendKind::Mpv).unwrap();
        assert_eq!(request.mpv_args, ["--ytdl-format=audio", "--vid=no"]);
        assert!(request.audio_only);
        assert_eq!(request.resolution, "Audio only");
        assert_eq!(request.http_headers, None);
        assert_eq!(request.url, URL);
        assert!(!request
            .mpv_args
            .iter()
            .any(|arg| arg.contains("example.com")));

        let native = native_request(
            BackendKind::Native,
            ResolvedStream {
                url: "https://media.example.com/resolved".to_owned(),
                http_headers: Some(vec![("Referer".into(), URL.to_owned())]),
                audio_only: true,
                title: "Resolved title".into(),
                duration: Some(12.5),
                format_id: "audio".into(),
                height: None,
                resolution: "Audio only".into(),
            },
        );
        assert!(native.audio_only);
        assert!(native.mpv_args.is_empty());
        assert_eq!(native.format_id, "audio");
        assert_eq!(native.duration, Some(12.5));
        assert_eq!(native.http_headers.unwrap()[0].0, "Referer");
    }

    #[test]
    fn confirmation_remembers_the_selected_height() {
        let mut ui = UrlUi::new(UrlUiConfig {
            backend: BackendKind::Mpv,
            ..UrlUiConfig::default()
        });
        let prompt = prompt_for(BackendKind::Mpv);
        let selected = prompt
            .choices
            .iter()
            .find(|choice| choice.quality == Quality::P1080)
            .unwrap()
            .clone();
        assert!(matches!(
            ui.start_preparation(URL, selected, BackendKind::Mpv),
            Some(UrlAction::Play(_))
        ));
        assert_eq!(ui.config.preferred_height, Some(1080));
        assert!(matches!(ui.state, State::Idle));
    }

    #[test]
    fn stale_generation_is_ignored_and_current_metadata_opens_quality() {
        let mut ui = UrlUi::default();
        ui.generation = 2;
        ui.state = State::Loading {
            url: URL.to_owned(),
            backend: BackendKind::Native,
            focus_pending: true,
        };
        let prompt = prompt_for(BackendKind::Native);
        assert!(ui
            .accept_worker_message(WorkerMessage::Metadata {
                generation: 1,
                url: URL.to_owned(),
                result: Ok(prompt.clone()),
            })
            .is_none());
        assert!(matches!(ui.state, State::Loading { .. }));

        assert!(ui
            .accept_worker_message(WorkerMessage::Metadata {
                generation: 2,
                url: URL.to_owned(),
                result: Ok(prompt),
            })
            .is_none());
        assert!(matches!(ui.state, State::Quality { .. }));
    }

    #[test]
    fn stale_resolved_generation_url_and_choice_are_ignored() {
        let prompt = prompt_for(BackendKind::Native);
        let choice = prompt.choices[0].clone();
        let other_choice = prompt.choices[1].clone();
        let mut ui = UrlUi::default();
        ui.generation = 3;
        ui.state = State::Preparing {
            url: URL.to_owned(),
            choice: choice.clone(),
            backend: BackendKind::Native,
            focus_pending: true,
        };
        for message in [
            WorkerMessage::Resolved {
                generation: 2,
                url: URL.to_owned(),
                choice: Box::new(choice.clone()),
                result: Ok(stream_for(&choice)),
            },
            WorkerMessage::Resolved {
                generation: 3,
                url: "https://example.com/other".to_owned(),
                choice: Box::new(choice.clone()),
                result: Ok(stream_for(&choice)),
            },
            WorkerMessage::Resolved {
                generation: 3,
                url: URL.to_owned(),
                choice: Box::new(other_choice),
                result: Ok(stream_for(&choice)),
            },
        ] {
            assert!(ui.accept_worker_message(message).is_none());
            assert!(matches!(ui.state, State::Preparing { .. }));
        }

        assert!(matches!(
            ui.accept_worker_message(WorkerMessage::Resolved {
                generation: 3,
                url: URL.to_owned(),
                choice: Box::new(choice.clone()),
                result: Ok(stream_for(&choice)),
            }),
            Some(UrlAction::Play(_))
        ));
        assert!(matches!(ui.state, State::Idle));
    }

    #[test]
    fn worker_errors_keep_context_and_retry_target() {
        let mut ui = UrlUi::default();
        ui.generation = 5;
        ui.state = State::Loading {
            url: URL.to_owned(),
            backend: BackendKind::Native,
            focus_pending: true,
        };
        ui.accept_worker_message(WorkerMessage::Metadata {
            generation: 5,
            url: URL.to_owned(),
            result: Err("yt-dlp was not found. Install it with winget.".to_owned()),
        });
        let State::Error {
            message,
            retry_url,
            backend,
            focus_pending,
        } = &ui.state
        else {
            panic!("expected error state");
        };
        assert!(message.contains("Could not fetch stream information"));
        assert!(message.contains("winget"));
        assert_eq!(retry_url, URL);
        assert_eq!(*backend, BackendKind::Native);
        assert!(*focus_pending);

        let choice = prompt_for(BackendKind::Native).choices[0].clone();
        ui.generation = 6;
        ui.state = State::Preparing {
            url: URL.to_owned(),
            choice: choice.clone(),
            backend: BackendKind::Native,
            focus_pending: true,
        };
        ui.accept_worker_message(WorkerMessage::Resolved {
            generation: 6,
            url: URL.to_owned(),
            choice: Box::new(choice),
            result: Err("network request failed".to_owned()),
        });
        let State::Error { message, .. } = &ui.state else {
            panic!("expected error state");
        };
        assert!(message.contains("Could not resolve the selected quality"));
        assert!(message.contains("network request failed"));
    }

    #[test]
    fn empty_quality_result_becomes_retryable_error() {
        let mut ui = UrlUi::default();
        ui.generation = 4;
        ui.state = State::Loading {
            url: URL.to_owned(),
            backend: BackendKind::Native,
            focus_pending: true,
        };
        let prompt = QualityPrompt {
            url: URL.to_owned(),
            title: None,
            duration_secs: None,
            uploader: None,
            is_live: false,
            choices: Vec::new(),
        };
        ui.accept_worker_message(WorkerMessage::Metadata {
            generation: 4,
            url: URL.to_owned(),
            result: Ok(prompt),
        });
        let State::Error {
            message,
            retry_url,
            backend,
            focus_pending,
        } = &ui.state
        else {
            panic!("expected error state");
        };
        assert!(message.contains("no usable quality choices"));
        assert_eq!(retry_url, URL);
        assert_eq!(*backend, BackendKind::Native);
        assert!(*focus_pending);
        assert!(can_retry(*backend, retry_url));
    }

    #[test]
    fn cancel_clears_state_and_cancels_worker_token() {
        let mut ui = UrlUi::default();
        let token = CancelToken::new();
        ui.worker_cancel = Some(token.clone());
        ui.state = State::Preparing {
            url: URL.to_owned(),
            choice: prompt_for(BackendKind::Native).choices[0].clone(),
            backend: BackendKind::Native,
            focus_pending: true,
        };
        assert!(matches!(ui.cancel(), Some(UrlAction::Cancelled)));
        assert!(token.is_cancelled());
        assert!(matches!(ui.state, State::Idle));
        assert!(ui.worker_rx.is_none());
        assert!(ui.worker_cancel.is_none());
        assert!(ui.cancel().is_none());

        let token_while_rendering = CancelToken::new();
        ui.worker_cancel = Some(token_while_rendering.clone());
        assert!(matches!(ui.cancel_active_flow(), UrlAction::Cancelled));
        assert!(token_while_rendering.is_cancelled());

        ui.begin_url_input();
        assert!(matches!(
            ui.state,
            State::UrlInput {
                focus_pending: true,
                ..
            }
        ));
        assert!(matches!(ui.cancel(), Some(UrlAction::Cancelled)));
        assert!(matches!(ui.state, State::Idle));
    }

    #[test]
    fn cancelled_generation_cannot_emit_playback() {
        let choice = prompt_for(BackendKind::Native).choices[0].clone();
        let stream = stream_for(&choice);
        let mut ui = UrlUi::default();
        ui.generation = 8;
        ui.state = State::Preparing {
            url: URL.to_owned(),
            choice: choice.clone(),
            backend: BackendKind::Native,
            focus_pending: true,
        };
        assert!(matches!(ui.cancel(), Some(UrlAction::Cancelled)));
        assert!(ui
            .accept_worker_message(WorkerMessage::Resolved {
                generation: 8,
                url: URL.to_owned(),
                choice: Box::new(choice),
                result: Ok(stream),
            })
            .is_none());
        assert!(matches!(ui.state, State::Idle));
    }

    #[test]
    fn restarting_flow_cancels_and_disconnects_the_previous_worker() {
        let token = CancelToken::new();
        let (tx, rx) = mpsc::channel();
        let mut ui = UrlUi::default();
        ui.generation = 7;
        ui.state = State::Error {
            message: "old error".to_owned(),
            retry_url: URL.to_owned(),
            backend: BackendKind::Auto,
            focus_pending: true,
        };
        ui.worker_rx = Some(rx);
        ui.worker_cancel = Some(token.clone());

        ui.begin_with_backend(URL, BackendKind::Auto);

        assert_eq!(ui.generation, 8);
        assert!(token.is_cancelled());
        assert!(ui.worker_rx.is_none());
        assert!(ui.worker_cancel.is_none());
        assert!(tx
            .send(WorkerMessage::Metadata {
                generation: 7,
                url: URL.to_owned(),
                result: Ok(prompt_for(BackendKind::Native)),
            })
            .is_err());
        assert!(matches!(ui.state, State::Error { .. }));
    }

    #[test]
    fn worker_repaint_requires_busy_state_and_a_live_receiver() {
        let (_tx, rx) = mpsc::channel();
        let mut ui = UrlUi::default();
        ui.state = State::Loading {
            url: URL.to_owned(),
            backend: BackendKind::Native,
            focus_pending: true,
        };
        ui.worker_rx = Some(rx);
        assert!(ui.needs_worker_repaint());

        ui.state = State::Quality {
            prompt: prompt_for(BackendKind::Native),
            selected: 0,
            backend: BackendKind::Native,
            focus_pending: true,
        };
        assert!(!ui.needs_worker_repaint());

        ui.state = State::Loading {
            url: URL.to_owned(),
            backend: BackendKind::Native,
            focus_pending: true,
        };
        ui.worker_rx = None;
        assert!(!ui.needs_worker_repaint());
    }

    #[test]
    fn dropping_active_ui_cancels_worker_and_clears_focus_guard() {
        let token = CancelToken::new();
        let guard = Arc::new(Mutex::new(Some((
            egui::ViewportId::ROOT,
            egui::Id::unique("nova_url_ui_test_focus"),
        ))));
        {
            let mut ui = UrlUi::default();
            ui.state = State::Loading {
                url: URL.to_owned(),
                backend: BackendKind::Native,
                focus_pending: true,
            };
            ui.worker_cancel = Some(token.clone());
            ui.focus_guard = guard.clone();
            assert!(ui.is_active());
        }
        assert!(token.is_cancelled());
        assert!(guard.lock().unwrap().is_none());
    }

    #[test]
    fn display_title_is_sanitized_and_truncated_by_characters() {
        let title = sanitize_display(Some("  First\nline\u{202e}second  "), MAX_TITLE_CHARS);
        assert_eq!(title, "First line second");
        let long = sanitize_display(Some(&"x".repeat(200)), MAX_TITLE_CHARS);
        assert_eq!(long.chars().count(), MAX_TITLE_CHARS);
        assert!(long.ends_with('…'));
        assert_eq!(sanitize_display(None, MAX_TITLE_CHARS), "Untitled video");
    }

    #[test]
    fn duration_format_handles_missing_and_hours() {
        assert_eq!(format_duration(None), "--:--");
        assert_eq!(format_duration(Some(65.9)), "1:05");
        assert_eq!(format_duration(Some(3661.0)), "1:01:01");
        assert_eq!(format_duration(Some(f64::NAN)), "--:--");
    }
}

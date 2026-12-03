//! Host-driven GPUI "open network source" dialog.
//!
//! The view owns presentation, text editing and queued [`OpenDialogEvent`]s.
//! Validation, discovery and authentication stay with the host: it performs the
//! work, feeds results back with the request ID from the event, and drains the
//! queue with [`OpenDialogView::events`]. Stale results are rejected by the
//! existing `network_source_ui` and `url_prompt` state machines. No socket,
//! playback, credential store or settings write happens here.

use std::fmt;

use gpui::prelude::*;
use gpui::{
    div, px, relative, rgb, App, ClickEvent, Context, ElementId, FontWeight, Keystroke, Render,
    Window,
};

use crate::net_upnp::{DeviceDescription, DiscoveredDevice};
use crate::network_auth::{Credential, PendingPrompt};
use crate::network_source_ui::{
    self, AuthPromptView, DescriptionFetchRequest, DialogState, InputMode, NetworkSourceUi,
    RecentRow, UpnpDeviceRow, ValidatedSource,
};
use crate::text_edit::{self, KeyEdit, TextEditState};
use crate::url_prompt::{
    self, FormatChoice, PromptSource, PromptState, ResolveRequest, UrlPromptModel,
};
use crate::ytdlp::Quality;

use crate::palette::*;
const MASK: char = '•';

/// Which field receives typed keys. Tab cycles modes while only the source
/// field exists, and cycles fields while an auth prompt is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldFocus {
    Source,
    Username,
    Password,
}

/// A source the host may open. Both forms expose only redacted display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenSource {
    Network(ValidatedSource),
    Prompt(PromptSource),
}

impl OpenSource {
    pub fn display(&self) -> String {
        match self {
            Self::Network(source) => source.label().to_owned(),
            Self::Prompt(source) => source.display(),
        }
    }

    pub fn value(&self) -> &str {
        match self {
            Self::Network(source) => source.value(),
            Self::Prompt(source) => source.as_str(),
        }
    }

    pub fn mode(&self) -> InputMode {
        match self {
            Self::Network(source) => source.mode(),
            Self::Prompt(_) => InputMode::Url,
        }
    }
}

/// The two validation paths: a direct network source, or URL/magnet metadata
/// resolution that produces the quality list.
#[derive(Clone)]
pub enum ValidationRequest {
    Source(network_source_ui::ValidationRequest),
    Quality(ResolveRequest),
}

impl ValidationRequest {
    pub fn mode(&self) -> InputMode {
        match self {
            Self::Source(request) => request.mode,
            Self::Quality(_) => InputMode::Url,
        }
    }

    pub fn is_quality(&self) -> bool {
        matches!(self, Self::Quality(_))
    }

    /// Redacted text for logs and diagnostics; never the raw paste.
    pub fn display(&self) -> String {
        match self {
            Self::Source(request) => {
                network_source_ui::redacted_display(&request.text, request.mode)
            }
            Self::Quality(request) => request.source().display(),
        }
    }
}

impl fmt::Debug for ValidationRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(request) => f
                .debug_struct("Source")
                .field("id", &request.id)
                .field("mode", &request.mode)
                .field("display", &self.display())
                .finish(),
            Self::Quality(request) => f.debug_tuple("Quality").field(request).finish(),
        }
    }
}

/// Actions the host must perform. Credentials are plaintext only here, so the
/// event's `Debug` output redacts them.
pub enum OpenDialogEvent {
    Open {
        source: OpenSource,
        quality: Option<Quality>,
    },
    FetchUpnpDescription(DescriptionFetchRequest),
    Validate(ValidationRequest),
    Cancel,
    Authenticate {
        username: String,
        password: String,
        remember: bool,
    },
    AddRecent(OpenSource),
}

impl fmt::Debug for OpenDialogEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open { source, quality } => f
                .debug_struct("Open")
                .field("source", &source.display())
                .field("quality", quality)
                .finish(),
            // The LOCATION in a fetch request may carry a token in its path.
            Self::FetchUpnpDescription(request) => f
                .debug_struct("FetchUpnpDescription")
                .field("id", &request.id)
                .field("device_key", &request.device_key)
                .finish(),
            Self::Validate(request) => f.debug_tuple("Validate").field(request).finish(),
            Self::Cancel => f.write_str("Cancel"),
            Self::Authenticate {
                username: _,
                password: _,
                remember,
            } => f
                .debug_struct("Authenticate")
                .field("username", &"<redacted>")
                .field("password", &"<redacted>")
                .field("remember", remember)
                .finish(),
            Self::AddRecent(source) => f.debug_tuple("AddRecent").field(&source.display()).finish(),
        }
    }
}

impl PartialEq for OpenDialogEvent {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Open {
                    source: left,
                    quality: left_quality,
                },
                Self::Open {
                    source: right,
                    quality: right_quality,
                },
            ) => left == right && left_quality == right_quality,
            (Self::FetchUpnpDescription(left), Self::FetchUpnpDescription(right)) => left == right,
            (Self::Validate(left), Self::Validate(right)) => {
                format!("{left:?}") == format!("{right:?}")
            }
            (Self::Cancel, Self::Cancel) => true,
            (
                Self::Authenticate {
                    username: left_user,
                    password: left_pass,
                    remember: left_remember,
                },
                Self::Authenticate {
                    username: right_user,
                    password: right_pass,
                    remember: right_remember,
                },
            ) => {
                left_user == right_user
                    && left_pass == right_pass
                    && left_remember == right_remember
            }
            (Self::AddRecent(left), Self::AddRecent(right)) => left == right,
            _ => false,
        }
    }
}

impl Eq for OpenDialogEvent {}

pub struct OpenDialogView {
    network: NetworkSourceUi,
    prompt: UrlPromptModel,
    field: TextEditState,
    username: TextEditState,
    password: TextEditState,
    focus: FieldFocus,
    auth_id: Option<network_source_ui::RequestId>,
    notice: Option<String>,
    events: Vec<OpenDialogEvent>,
}

impl Default for OpenDialogView {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for OpenDialogView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenDialogView")
            .field("mode", &self.mode())
            .field("network", &self.network.state())
            .field("display", &self.display_text())
            .field("prompt", &self.prompt.state())
            .field("auth", &self.network.auth_prompt())
            .field("password_chars", &self.password.text().chars().count())
            .finish_non_exhaustive()
    }
}

impl OpenDialogView {
    pub fn new() -> Self {
        Self::with_default_height(None)
    }

    /// `default_height` is the quality pre-selected when metadata arrives.
    pub fn with_default_height(default_height: Option<u32>) -> Self {
        Self {
            network: NetworkSourceUi::new(),
            prompt: UrlPromptModel::new(default_height),
            field: TextEditState::with_limits(
                "URL, magnet link, or network path",
                text_edit::DEFAULT_MAX_BYTES,
                text_edit::DEFAULT_MAX_CHARS,
            ),
            username: TextEditState::with_limits(
                "Username",
                text_edit::DEFAULT_MAX_BYTES,
                text_edit::DEFAULT_MAX_CHARS,
            ),
            password: TextEditState::with_limits(
                "Password",
                text_edit::DEFAULT_MAX_BYTES,
                text_edit::DEFAULT_MAX_CHARS,
            ),
            focus: FieldFocus::Source,
            auth_id: None,
            notice: None,
            events: Vec::new(),
        }
    }

    pub fn mode(&self) -> InputMode {
        self.network.mode()
    }

    /// Changing mode clears the draft and invalidates outstanding requests.
    pub fn set_mode(&mut self, mode: InputMode) -> bool {
        if !self.network.set_mode(mode) {
            return false;
        }
        self.field.clear();
        self.prompt.cancel();
        self.focus = FieldFocus::Source;
        self.notice = None;
        true
    }

    /// Redacted text drawn in the source field.
    pub fn display_text(&self) -> String {
        let text = self.field.text();
        if text.is_empty() {
            return self.field.placeholder().to_owned();
        }
        if text
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("magnet:?"))
        {
            url_prompt::redact_url(text)
        } else {
            network_source_ui::redacted_display(text, self.mode())
        }
    }

    pub fn has_text(&self) -> bool {
        !self.field.is_empty()
    }

    /// Prefill the source field, for example with a magnet already on the clipboard.
    pub fn set_source_text(&mut self, text: &str) {
        self.field.set_text(text);
    }

    pub fn error_text(&self) -> Option<&str> {
        match self.prompt.state() {
            PromptState::Error { message, .. } => Some(message),
            _ => match self.network.state() {
                DialogState::Error { message, .. } => Some(message),
                _ => None,
            },
        }
    }

    pub fn status_text(&self) -> &str {
        match self.prompt.state() {
            PromptState::Resolving { .. } => "Resolving qualities…",
            PromptState::Choose { .. } => "Choose a quality",
            PromptState::Error { .. } => "Could not resolve qualities",
            _ => match self.network.state() {
                DialogState::Validating { .. } => "Validating source…",
                DialogState::Ready { .. } => "Ready to open",
                DialogState::Opening { .. } => "Opening source…",
                DialogState::Cancelled => "Cancelled",
                DialogState::Error { .. } => "Could not open source",
                DialogState::Editing => "Enter a network source",
            },
        }
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn qualities(&self) -> &[FormatChoice] {
        self.prompt.choices()
    }

    pub fn selected_quality(&self) -> Option<Quality> {
        self.prompt.selected_quality()
    }

    pub fn select_quality(&mut self, quality: Quality) -> bool {
        self.prompt.select_quality(quality)
    }

    pub fn devices(&self) -> Vec<UpnpDeviceRow> {
        self.network.upnp_devices()
    }

    pub fn recents(&self) -> Vec<RecentRow> {
        self.network.recents()
    }

    pub fn cursor(&self) -> Option<usize> {
        self.network.cursor()
    }

    pub fn auth_prompt(&self) -> Option<&AuthPromptView> {
        self.network.auth_prompt()
    }

    /// Request ID of the last submitted credential; the host uses it when
    /// reporting the authentication result.
    pub fn auth_request_id(&self) -> Option<network_source_ui::RequestId> {
        self.auth_id
    }

    /// Dots drawn for the password field. The plaintext is never rendered.
    pub fn masked_password(&self) -> String {
        std::iter::repeat_n(MASK, self.password.text().chars().count()).collect()
    }

    pub fn has_username(&self) -> bool {
        !self.username.is_empty()
    }

    pub fn events(&mut self) -> Vec<OpenDialogEvent> {
        std::mem::take(&mut self.events)
    }

    // -- Host feeds. Every result is accepted only by its current request. --

    pub fn set_devices(&mut self, devices: Vec<DiscoveredDevice>) -> usize {
        self.network.set_devices(devices)
    }

    /// Seed the visible recent list from host-owned storage, newest first.
    pub fn set_recents(&mut self, sources: Vec<ValidatedSource>) {
        self.network.clear_recents();
        for source in sources.iter().rev() {
            self.network.remember_source(source);
        }
    }

    pub fn validation_succeeded(
        &mut self,
        id: network_source_ui::RequestId,
        source: ValidatedSource,
    ) -> bool {
        self.network.validation_succeeded(id, source)
    }

    pub fn validation_failed(&mut self, id: network_source_ui::RequestId, message: &str) -> bool {
        self.network.validation_failed(id, message)
    }

    pub fn quality_resolved(
        &mut self,
        id: url_prompt::RequestId,
        choices: Vec<FormatChoice>,
    ) -> bool {
        self.prompt.resolve_succeeded(id, choices)
    }

    pub fn quality_failed(&mut self, id: url_prompt::RequestId, message: &str) -> bool {
        self.prompt.resolve_failed(id, message)
    }

    pub fn description_succeeded(
        &mut self,
        id: network_source_ui::RequestId,
        description: &DeviceDescription,
    ) -> bool {
        self.network.description_succeeded(id, description)
    }

    pub fn description_failed(&mut self, id: network_source_ui::RequestId, message: &str) -> bool {
        self.network.description_failed(id, message)
    }

    /// Surface a host-owned `network_auth` prompt. No credential is retained.
    pub fn show_auth_prompt(&mut self, pending: &PendingPrompt) -> bool {
        if self.network.show_auth_prompt(pending).is_none() {
            return false;
        }
        self.username.clear();
        self.password.clear();
        self.focus = FieldFocus::Username;
        true
    }

    pub fn auth_succeeded(&mut self, id: network_source_ui::RequestId) -> bool {
        if self.auth_id != Some(id) {
            return false;
        }
        self.auth_id = None;
        self.notice = Some("Authenticated".to_owned());
        true
    }

    pub fn auth_failed(&mut self, id: network_source_ui::RequestId, message: &str) -> bool {
        if self.auth_id != Some(id) {
            return false;
        }
        self.network.open_failed(id, message)
    }

    /// Queue a recent-source write for the host and show it locally.
    pub fn add_recent(&mut self, source: ValidatedSource) {
        self.events
            .push(OpenDialogEvent::AddRecent(OpenSource::Network(
                source.clone(),
            )));
        self.network.remember_source(&source);
    }

    pub fn request_description(&mut self) -> bool {
        let Some(request) = self.network.request_description() else {
            return false;
        };
        self.events
            .push(OpenDialogEvent::FetchUpnpDescription(request));
        true
    }

    /// Cancel outstanding work and emit one `Cancel`. Repeated cancels are no-ops.
    pub fn cancel(&mut self) -> bool {
        if !self.network.cancel() {
            return false;
        }
        self.prompt.cancel();
        self.auth_id = None;
        self.username.clear();
        self.password.clear();
        self.notice = None;
        self.events.push(OpenDialogEvent::Cancel);
        true
    }

    // -- Keyboard and activation --

    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        let key = keystroke.key.as_str();
        let ctrl = keystroke.modifiers.control
            && !keystroke.modifiers.alt
            && !keystroke.modifiers.platform;
        let shift = keystroke.modifiers.shift;
        if matches!(key, "escape" | "esc") {
            return self.cancel();
        }
        if key == "tab" && !ctrl {
            if self.network.auth_prompt().is_some() {
                self.focus = match self.focus {
                    FieldFocus::Source => FieldFocus::Username,
                    FieldFocus::Username => FieldFocus::Password,
                    FieldFocus::Password => FieldFocus::Source,
                };
            } else {
                let index = InputMode::ALL
                    .iter()
                    .position(|mode| *mode == self.mode())
                    .expect("mode is always in ALL");
                let next = if shift {
                    (index + InputMode::ALL.len() - 1) % InputMode::ALL.len()
                } else {
                    (index + 1) % InputMode::ALL.len()
                };
                self.set_mode(InputMode::ALL[next]);
            }
            return true;
        }
        if matches!(key, "enter" | "return") && !ctrl {
            return self.activate();
        }
        if matches!(key, "up" | "down") {
            return self.move_list(if key == "up" { -1 } else { 1 });
        }
        if key == "f2" {
            return self.request_description();
        }
        let edit = text_edit::key_edit(&edit_key(keystroke), ctrl, shift);
        if edit == KeyEdit::None || matches!(edit, KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste) {
            return false;
        }
        match self.focus {
            FieldFocus::Source => {
                self.field.apply(edit, "");
                // A different draft invalidates both pending results.
                self.prompt.cancel();
                self.network.paste(self.field.text()).ok();
            }
            FieldFocus::Username => {
                self.username.apply(edit, "");
            }
            FieldFocus::Password => {
                self.password.apply(edit, "");
            }
        }
        true
    }

    fn move_list(&mut self, delta: isize) -> bool {
        let choices = self.prompt.choices();
        if !choices.is_empty() {
            let current = self
                .prompt
                .selected_quality()
                .and_then(|quality| choices.iter().position(|choice| choice.quality == quality))
                .unwrap_or(0) as isize;
            let next = (current + delta).rem_euclid(choices.len() as isize) as usize;
            return self.prompt.select_quality(choices[next].quality);
        }
        if self.mode() == InputMode::Upnp && self.devices().is_empty() {
            return false;
        }
        if self.mode() == InputMode::Recent && self.recents().is_empty() {
            return false;
        }
        self.network.apply_key(if delta < 0 {
            network_source_ui::KeyIntent::MoveUp
        } else {
            network_source_ui::KeyIntent::MoveDown
        });
        true
    }

    fn activate(&mut self) -> bool {
        if matches!(self.network.state(), DialogState::Ready { .. }) {
            self.confirm_network();
            return true;
        }
        if matches!(self.prompt.state(), PromptState::Choose { .. }) {
            self.confirm_prompt();
            return true;
        }
        if self.network.auth_prompt().is_some() && self.focus != FieldFocus::Source {
            return self.submit_auth();
        }
        self.begin_validation()
    }

    fn begin_validation(&mut self) -> bool {
        let text = self.field.text();
        if self.mode() == InputMode::Url {
            if let Ok(source) = PromptSource::parse(text) {
                if source.is_magnet() {
                    let open = OpenSource::Prompt(source);
                    self.events.push(OpenDialogEvent::Open {
                        source: open.clone(),
                        quality: None,
                    });
                    self.events.push(OpenDialogEvent::AddRecent(open));
                    self.notice = None;
                    return true;
                }
            }
        }
        if self.mode() == InputMode::Url && url_prompt::is_supported_source(text) {
            if self.prompt.paste(text).is_err() {
                return false;
            }
            let Ok(request) = self.prompt.begin_resolve() else {
                return false;
            };
            // Invalidate any earlier network pass without cancelling the dialog.
            let _ = self.network.paste(text);
            self.notice = None;
            self.events
                .push(OpenDialogEvent::Validate(ValidationRequest::Quality(
                    request,
                )));
            return true;
        }
        // List modes validate the selected row, not the text field.
        if matches!(self.mode(), InputMode::Url | InputMode::Smb)
            && self.network.paste(text).is_err()
        {
            return false;
        }
        self.prompt.cancel();
        let Ok(request) = self.network.begin_validation() else {
            return false;
        };
        self.notice = None;
        self.events
            .push(OpenDialogEvent::Validate(ValidationRequest::Source(
                request,
            )));
        true
    }

    fn confirm_network(&mut self) {
        let Ok(intent) = self.network.confirm() else {
            return;
        };
        let source = OpenSource::Network(intent.source.clone());
        self.events.push(OpenDialogEvent::Open {
            source: source.clone(),
            quality: None,
        });
        self.events.push(OpenDialogEvent::AddRecent(source));
        self.network.remember_source(&intent.source);
    }

    fn confirm_prompt(&mut self) {
        let Ok(confirmed) = self.prompt.confirm() else {
            return;
        };
        let source = OpenSource::Prompt(confirmed.source.clone());
        self.events.push(OpenDialogEvent::Open {
            source: source.clone(),
            quality: Some(confirmed.choice.quality),
        });
        self.events.push(OpenDialogEvent::AddRecent(source));
        if let Ok(validated) =
            network_source_ui::validate_source(confirmed.source.as_str(), InputMode::Url)
        {
            self.network.remember_source(&validated);
        }
    }

    fn submit_auth(&mut self) -> bool {
        let Some(prompt) = self.network.auth_prompt().cloned() else {
            return false;
        };
        let username = self.username.text().to_owned();
        let password = self.password.text().to_owned();
        let Ok(credential) = Credential::new(username.clone(), password.clone()) else {
            self.notice = Some("Invalid username or password".to_owned());
            return true;
        };
        let Some(submit) = self.network.submit_credential(credential) else {
            return false;
        };
        self.auth_id = Some(submit.id);
        self.events.push(OpenDialogEvent::Authenticate {
            username,
            password,
            remember: prompt.remember_device,
        });
        // The dialog keeps no copy of the submitted secret.
        self.username.clear();
        self.password.clear();
        self.focus = FieldFocus::Source;
        true
    }
}

impl Render for OpenDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .occlude()
            .w(px(580.0))
            .max_h(relative(0.86))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_lg()
            .shadow_lg()
            .flex()
            .flex_col()
            .font_family("Geist")
            .text_color(rgb(TEXT))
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
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Open source"),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(TEXT_DIM))
                            .child("Tab  mode · Enter  open · Esc  cancel"),
                    ),
            )
            .child(self.mode_tabs(cx))
            .child(
                div()
                    .id("open-dialog-body")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .px(px(18.0))
                    .py(px(10.0))
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(self.body(cx)),
            )
            .when(self.network.auth_prompt().is_some(), |this| {
                this.child(self.auth_panel(cx))
            })
            .child(self.footer(cx))
    }
}

impl OpenDialogView {
    fn mode_tabs(&self, cx: &Context<Self>) -> gpui::Div {
        let mut row = div()
            .flex()
            .gap(px(6.0))
            .px(px(18.0))
            .py(px(10.0))
            .border_b_1()
            .border_color(rgb(BORDER));
        for mode in InputMode::ALL {
            let selected = self.mode() == mode;
            let label = mode_label(mode);
            row = row.child(
                div()
                    .id(ElementId::Name(format!("open-mode-{label}").into()))
                    .h(px(30.0))
                    .px(px(12.0))
                    .rounded_md()
                    .flex()
                    .items_center()
                    .text_size(px(11.5))
                    .cursor_pointer()
                    .bg(if selected {
                        rgb(SURFACE_HOVER)
                    } else {
                        rgb(SURFACE_ALT)
                    })
                    .text_color(rgb(TEXT))
                    .hover(|style| style.bg(rgb(SURFACE_HOVER)).text_color(rgb(TEXT)))
                    .child(label)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.set_mode(mode);
                        cx.notify();
                    })),
            );
        }
        row
    }

    fn body(&self, cx: &Context<Self>) -> gpui::AnyElement {
        match self.mode() {
            InputMode::Url | InputMode::Smb => self.entry_body(cx).into_any_element(),
            InputMode::Upnp => self.upnp_body(cx).into_any_element(),
            InputMode::Recent => self.recent_body(cx).into_any_element(),
        }
    }

    fn entry_body(&self, cx: &Context<Self>) -> gpui::Div {
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(section_label("Source"))
            .child(
                div()
                    .id("open-dialog-field")
                    .h(px(38.0))
                    .px(px(10.0))
                    .rounded_md()
                    .bg(rgb(SURFACE_ALT))
                    .border_1()
                    .border_color(if self.focus == FieldFocus::Source {
                        rgb(ACCENT)
                    } else {
                        rgb(BORDER)
                    })
                    .flex()
                    .items_center()
                    .cursor_text()
                    .text_size(px(12.0))
                    .text_color(if self.has_text() {
                        rgb(TEXT)
                    } else {
                        rgb(TEXT_DIM)
                    })
                    .child(self.display_text())
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.focus = FieldFocus::Source;
                        cx.notify();
                    })),
            );
        if let Some(error) = self.error_text() {
            body = body.child(
                div()
                    .id("open-dialog-error")
                    .text_size(px(11.0))
                    .text_color(rgb(DANGER))
                    .child(error.to_owned()),
            );
        } else if let Some(notice) = self.notice() {
            body = body.child(
                div()
                    .text_size(px(11.0))
                    .text_color(rgb(TEXT_DIM))
                    .child(notice.to_owned()),
            );
        }
        if !self.qualities().is_empty() {
            body = body
                .child(section_label("Quality"))
                .child(self.quality_list(cx));
        }
        body
    }

    fn quality_list(&self, cx: &Context<Self>) -> gpui::Div {
        let selected = self.selected_quality();
        let mut list = div().flex().flex_col().gap(px(2.0));
        for (index, choice) in self.qualities().iter().enumerate() {
            let active = Some(choice.quality) == selected;
            let quality = choice.quality;
            let label = choice.label.clone();
            list = list.child(
                div()
                    .id(ElementId::named_usize("open-quality", index))
                    .h(px(30.0))
                    .px(px(10.0))
                    .rounded_md()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(11.5))
                    .bg(if active {
                        rgb(SURFACE_HOVER)
                    } else {
                        rgb(SURFACE)
                    })
                    .text_color(rgb(TEXT))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(SURFACE_ALT)))
                    .child(
                        div()
                            .w(px(14.0))
                            .text_color(rgb(ACCENT_TEXT))
                            .child(if active { "●" } else { "" }),
                    )
                    .child(label)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.select_quality(quality);
                        cx.notify();
                    })),
            );
        }
        list
    }

    fn upnp_body(&self, cx: &Context<Self>) -> gpui::Div {
        let devices = self.devices();
        let cursor = self.cursor();
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(section_label("Discovered devices"))
            .child(
                div()
                    .id("open-dialog-devices")
                    .max_h(px(220.0))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .children(devices.iter().enumerate().map(|(index, device)| {
                        let active = cursor == Some(index);
                        let label = device.label.clone();
                        let location = device.location_display.clone();
                        div()
                            .id(ElementId::named_usize("open-device", index))
                            .px(px(10.0))
                            .py(px(7.0))
                            .rounded_md()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .text_size(px(11.5))
                            .bg(if active {
                                rgb(SURFACE_HOVER)
                            } else {
                                rgb(SURFACE)
                            })
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(SURFACE_ALT)))
                            .child(label)
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(rgb(TEXT_DIM))
                                    .child(location),
                            )
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.network.apply_key(if index == 0 {
                                    network_source_ui::KeyIntent::Home
                                } else {
                                    network_source_ui::KeyIntent::MoveDown
                                });
                                for _ in 1..index {
                                    this.network
                                        .apply_key(network_source_ui::KeyIntent::MoveDown);
                                }
                                cx.notify();
                            }))
                    })),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(TEXT_DIM))
                    .child("F2  fetch device description"),
            );
        if let Some(error) = self.error_text() {
            body = body.child(
                div()
                    .id("open-dialog-error")
                    .text_size(px(11.0))
                    .text_color(rgb(DANGER))
                    .child(error.to_owned()),
            );
        }
        body
    }

    fn recent_body(&self, cx: &Context<Self>) -> gpui::Div {
        let recents = self.recents();
        let cursor = self.cursor();
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(section_label("Recent sources"))
            .child(
                div()
                    .id("open-dialog-recents")
                    .max_h(px(280.0))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .children(recents.iter().enumerate().map(|(index, recent)| {
                        let active = cursor == Some(index);
                        let label = recent.label.clone();
                        let mode = mode_label(recent.mode);
                        div()
                            .id(ElementId::named_usize("open-recent", index))
                            .h(px(30.0))
                            .px(px(10.0))
                            .rounded_md()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .text_size(px(11.5))
                            .bg(if active {
                                rgb(SURFACE_HOVER)
                            } else {
                                rgb(SURFACE)
                            })
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(SURFACE_ALT)))
                            .child(
                                div()
                                    .w(px(34.0))
                                    .text_size(px(9.5))
                                    .text_color(rgb(TEXT_DIM))
                                    .child(mode),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(label),
                            )
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.network.apply_key(network_source_ui::KeyIntent::Home);
                                for _ in 0..index {
                                    this.network
                                        .apply_key(network_source_ui::KeyIntent::MoveDown);
                                }
                                cx.notify();
                            }))
                    })),
            );
        if let Some(error) = self.error_text() {
            body = body.child(
                div()
                    .id("open-dialog-error")
                    .text_size(px(11.0))
                    .text_color(rgb(DANGER))
                    .child(error.to_owned()),
            );
        }
        body
    }

    fn auth_panel(&self, cx: &Context<Self>) -> gpui::Div {
        let prompt = self
            .network
            .auth_prompt()
            .expect("auth panel is drawn only for a prompt");
        let host = prompt.display_host.clone();
        let realm = prompt
            .realm_hint
            .clone()
            .unwrap_or_else(|| prompt.method.as_str().to_owned());
        let remember = prompt.remember_device;
        let attempts = prompt.attempts_remaining;
        let password = self.masked_password();
        div()
            .px(px(18.0))
            .py(px(10.0))
            .border_t_1()
            .border_color(rgb(BORDER))
            .bg(rgb(ON_ACCENT))
            .text_color(rgb(ON_LIGHT))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!("Authentication needed · {host}")),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(ON_LIGHT_DIM))
                    .child(format!("Realm: {realm} · {attempts} attempts remaining")),
            )
            .child(self.auth_field(
                "open-dialog-username",
                "Username",
                self.has_username(),
                self.focus == FieldFocus::Username,
                cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.focus = FieldFocus::Username;
                    cx.notify();
                }),
            ))
            .child(self.auth_field(
                "open-dialog-password",
                if password.is_empty() {
                    "Password"
                } else {
                    &password
                },
                !password.is_empty(),
                self.focus == FieldFocus::Password,
                cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.focus = FieldFocus::Password;
                    cx.notify();
                }),
            ))
            .child(
                div()
                    .id("open-dialog-remember")
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(11.0))
                    .cursor_pointer()
                    .child(
                        div()
                            .w(px(14.0))
                            .h(px(14.0))
                            .rounded_sm()
                            .border_1()
                            .border_color(if remember { rgb(ACCENT) } else { rgb(BORDER) })
                            .bg(if remember { rgb(ACCENT) } else { rgb(SURFACE) })
                            .text_color(if remember { rgb(ON_ACCENT) } else { rgb(TEXT) })
                            .child(if remember { "✓" } else { "" }),
                    )
                    .child("Remember on this device")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        if let Some(prompt) = this.network.auth_prompt() {
                            let remember = !prompt.remember_device;
                            this.network.set_remember(remember);
                        }
                        cx.notify();
                    })),
            )
    }

    fn auth_field(
        &self,
        element_id: &'static str,
        value: &str,
        filled: bool,
        focused: bool,
        click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(element_id)
            .h(px(32.0))
            .px(px(10.0))
            .rounded_md()
            .bg(rgb(SURFACE_ALT))
            .border_1()
            .border_color(if focused { rgb(ACCENT) } else { rgb(BORDER) })
            .flex()
            .items_center()
            .text_size(px(11.5))
            .text_color(if filled { rgb(TEXT) } else { rgb(TEXT_DIM) })
            .child(value.to_owned())
            .on_click(click)
    }

    fn footer(&self, cx: &Context<Self>) -> gpui::Div {
        let can_open = matches!(self.network.state(), DialogState::Ready { .. })
            || matches!(self.prompt.state(), PromptState::Choose { .. })
            || !self.field.is_empty()
            || matches!(self.mode(), InputMode::Upnp | InputMode::Recent);
        div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(18.0))
            .py(px(12.0))
            .border_t_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(if self.error_text().is_some() {
                        rgb(DANGER)
                    } else {
                        rgb(TEXT_DIM)
                    })
                    .child(self.status_text().to_owned()),
            )
            .child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("open-dialog-cancel")
                            .h(px(30.0))
                            .px(px(12.0))
                            .rounded_md()
                            .bg(rgb(BORDER))
                            .flex()
                            .items_center()
                            .text_size(px(11.5))
                            .cursor_pointer()
                            .child("Cancel")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.cancel();
                                cx.notify();
                            })),
                    )
                    .when(self.mode() == InputMode::Upnp, |this| {
                        this.child(
                            div()
                                .id("open-dialog-details")
                                .h(px(30.0))
                                .px(px(12.0))
                                .rounded_md()
                                .bg(rgb(BORDER))
                                .flex()
                                .items_center()
                                .text_size(px(11.5))
                                .cursor_pointer()
                                .child("Details")
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.request_description();
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        div()
                            .id("open-dialog-accept")
                            .h(px(30.0))
                            .px(px(14.0))
                            .rounded_md()
                            .bg(if can_open {
                                rgb(ACCENT)
                            } else {
                                rgb(SURFACE_DISABLED)
                            })
                            .text_color(if can_open {
                                rgb(ON_ACCENT)
                            } else {
                                rgb(TEXT_DIM)
                            })
                            .flex()
                            .items_center()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .cursor_pointer()
                            .child("Open")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.activate();
                                cx.notify();
                            })),
                    ),
            )
    }
}

fn mode_label(mode: InputMode) -> &'static str {
    match mode {
        InputMode::Url => "URL / Magnet",
        InputMode::Smb => "SMB",
        InputMode::Upnp => "UPnP",
        InputMode::Recent => "Recent",
    }
}

fn section_label(text: &'static str) -> gpui::Div {
    div()
        .text_size(px(9.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(MUTED))
        .child(text.to_ascii_uppercase())
}

fn edit_key(keystroke: &Keystroke) -> String {
    if !keystroke.modifiers.control && !keystroke.modifiers.alt && !keystroke.modifiers.platform {
        if let Some(key_char) = keystroke.key_char.as_deref() {
            if key_char.chars().count() == 1 {
                return key_char.to_owned();
            }
        }
    }
    keystroke.key.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network_auth::{AuthMethod, AuthScheme};
    use crate::settings::BackendKind;
    use crate::ytdlp;
    use serde_json::{json, Value};

    const MAGNET: &str = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Example";
    const URL: &str = "https://example.test/watch?v=abc123";
    const SECRET: &str = "s3cr3t-top-secret";

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn format(id: &str, height: Option<u64>) -> Value {
        json!({
            "format_id": id,
            "height": height,
            "width": height.map(|height| height * 16 / 9),
            "vcodec": "h264",
            "acodec": "aac",
            "ext": "mp4",
            "protocol": "https",
            "filesize": 10_000_000,
            "tbr": height.unwrap_or(128) as f64,
            "url": format!("https://media.example.test/{id}.mp4"),
        })
    }

    fn choices() -> Vec<FormatChoice> {
        let info = ytdlp::parse_metadata(
            &json!({ "formats": [format("audio", None), format("p720", Some(720)), format("p1080", Some(1080))] })
                .to_string(),
        )
        .unwrap();
        FormatChoice::from_metadata(&info, BackendKind::Mpv).unwrap()
    }

    fn device(ip: &str, usn: &str) -> DiscoveredDevice {
        DiscoveredDevice {
            location: format!("http://{ip}:80/desc.xml?token={SECRET}"),
            usn: usn.to_owned(),
            search_target: "urn:schemas-upnp-org:device:MediaServer:1".to_owned(),
        }
    }

    fn description() -> DeviceDescription {
        DeviceDescription {
            friendly_name: "Living Room".to_owned(),
            device_type: "urn:schemas-upnp-org:device:MediaServer:1".to_owned(),
            udn: "uuid:abc".to_owned(),
            url_base: None,
        }
    }

    fn ready_network(view: &mut OpenDialogView, input: &str) -> ValidatedSource {
        view.field.set_text(input);
        assert!(view.handle_key(&key("enter")));
        let event = view.events().pop().expect("validation event");
        let OpenDialogEvent::Validate(ValidationRequest::Source(request)) = event else {
            panic!("expected network validation, got {event:?}");
        };
        let source = network_source_ui::validate_source(&request.text, request.mode).unwrap();
        assert!(view.validation_succeeded(request.id, source.clone()));
        source
    }

    #[test]
    fn magnet_enter_opens_directly_without_resolution() {
        let mut view = OpenDialogView::new();
        view.field.set_text(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&amp;dn=Example",
        );
        assert!(view.handle_key(&key("enter")));
        let source = PromptSource::parse(MAGNET).unwrap();
        assert_eq!(
            view.events(),
            vec![
                OpenDialogEvent::Open {
                    source: OpenSource::Prompt(source.clone()),
                    quality: None,
                },
                OpenDialogEvent::AddRecent(OpenSource::Prompt(source)),
            ]
        );
        assert!(view.qualities().is_empty());
        assert!(!view.display_text().contains("0123456789abcdef"));
    }

    #[test]
    fn tab_switches_modes_and_enter_opens_a_network_source() {
        let mut view = OpenDialogView::new();
        assert_eq!(view.mode(), InputMode::Url);
        for mode in [
            InputMode::Smb,
            InputMode::Upnp,
            InputMode::Recent,
            InputMode::Url,
        ] {
            assert!(view.handle_key(&key("tab")));
            assert_eq!(view.mode(), mode);
        }
        assert!(view.handle_key(&key("shift-tab")));
        assert_eq!(view.mode(), InputMode::Recent);

        view.set_mode(InputMode::Smb);
        let source = ready_network(&mut view, r"\\server\share\movie.mkv");
        assert!(matches!(view.status_text(), "Ready to open"));
        assert!(view.handle_key(&key("enter")));
        assert_eq!(
            view.events(),
            vec![
                OpenDialogEvent::Open {
                    source: OpenSource::Network(source.clone()),
                    quality: None,
                },
                OpenDialogEvent::AddRecent(OpenSource::Network(source)),
            ]
        );
        assert_eq!(view.recents().len(), 1);
    }

    #[test]
    fn validation_errors_are_displayed_and_redacted() {
        let mut view = OpenDialogView::new();
        view.set_mode(InputMode::Smb);
        view.field.set_text(r"\\server\share");
        assert!(view.handle_key(&key("enter")));
        let event = view.events().pop().unwrap();
        let OpenDialogEvent::Validate(ValidationRequest::Source(request)) = event else {
            panic!("expected network validation");
        };
        assert!(view.validation_failed(
            request.id,
            &format!("failed https://user:{SECRET}@host.test/private?token=x")
        ));
        let shown = view.error_text().expect("error text").to_owned();
        assert!(shown.contains("failed"));
        assert!(!shown.contains(SECRET));
        assert!(!shown.contains("private"));
        assert!(!format!("{view:?}").contains(SECRET));
    }

    #[test]
    fn stale_quality_and_validation_results_are_ignored() {
        let mut view = OpenDialogView::new();
        view.field.set_text(URL);
        assert!(view.handle_key(&key("enter")));
        let old = view.events().pop().unwrap();
        let OpenDialogEvent::Validate(ValidationRequest::Quality(old)) = old else {
            panic!("expected quality request");
        };
        view.field.set_text("https://example.test/other");
        assert!(view.handle_key(&key("enter")));
        let current = view.events().pop().unwrap();
        let OpenDialogEvent::Validate(ValidationRequest::Quality(current)) = current else {
            panic!("expected quality request");
        };
        assert_ne!(format!("{old:?}"), format!("{current:?}"));
        assert!(!view.quality_resolved(old.id(), choices()));
        assert!(view.quality_resolved(current.id(), choices()));

        // A network validation replaced by a new paste also rejects its old id.
        let mut network = OpenDialogView::new();
        network.set_mode(InputMode::Smb);
        network.field.set_text(r"\\server\one");
        assert!(network.handle_key(&key("enter")));
        let old = network.events().pop().unwrap();
        let OpenDialogEvent::Validate(ValidationRequest::Source(old)) = old else {
            panic!("expected source request");
        };
        network.field.set_text(r"\\server\two");
        assert!(network.handle_key(&key("enter")));
        let current = network.events().pop().unwrap();
        let OpenDialogEvent::Validate(ValidationRequest::Source(current)) = current else {
            panic!("expected source request");
        };
        let stale = network_source_ui::validate_source(r"\\server\one", InputMode::Smb).unwrap();
        let fresh = network_source_ui::validate_source(r"\\server\two", InputMode::Smb).unwrap();
        assert!(!network.validation_succeeded(old.id, stale));
        assert!(network.validation_succeeded(current.id, fresh));
        assert!(matches!(network.network.state(), DialogState::Ready { .. }));
    }

    #[test]
    fn password_is_masked_and_dropped_on_submit() {
        let mut view = OpenDialogView::new();
        view.set_mode(InputMode::Smb);
        let _ = ready_network(&mut view, r"\\server\share");
        assert!(view.handle_key(&key("enter")));
        assert_eq!(view.events().len(), 2);

        let pending = PendingPrompt {
            scheme: AuthScheme::Webdavs,
            method: AuthMethod::Digest,
            display_host: "webdavs://dav.example.test/…".to_owned(),
            realm_hint: Some("Cameras".to_owned()),
            attempts_remaining: 3,
            remember_device: true,
        };
        assert!(view.show_auth_prompt(&pending));
        for character in "alice".chars() {
            assert!(view.handle_key(&key(&character.to_string())));
        }
        assert!(view.handle_key(&key("tab")));
        for character in SECRET.chars() {
            assert!(view.handle_key(&key(&character.to_string())));
        }
        assert_eq!(view.masked_password(), "•".repeat(SECRET.chars().count()));
        assert!(!view.masked_password().contains(SECRET));
        assert!(!format!("{view:?}").contains(SECRET));

        assert!(view.handle_key(&key("enter")));
        let events = view.events();
        let event = events.iter().find_map(|event| match event {
            OpenDialogEvent::Authenticate {
                username, password, ..
            } => Some((username, password)),
            _ => None,
        });
        let (username, password) = event.expect("authenticate event");
        assert_eq!(username, "alice");
        assert_eq!(password, SECRET);
        assert!(view.auth_request_id().is_some());
        assert!(view.masked_password().is_empty());
        assert!(!format!("{events:?}").contains(SECRET));
        assert!(!format!("{events:?}").contains("alice"));
        let id = view.auth_request_id().unwrap();
        assert!(view.auth_succeeded(id));
        assert!(!view.auth_succeeded(id));
    }

    #[test]
    fn upnp_devices_and_descriptions_use_request_ids() {
        let mut view = OpenDialogView::new();
        view.set_mode(InputMode::Upnp);
        assert_eq!(view.set_devices(vec![device("192.0.2.10", "uuid:a")]), 1);
        let row = view.devices().remove(0);
        assert_eq!(row.label, "UPnP uuid:a");
        assert!(!row.location_display.contains(SECRET));
        assert!(view.handle_key(&key("f2")));
        let event = view.events().pop().unwrap();
        let OpenDialogEvent::FetchUpnpDescription(ref request) = event else {
            panic!("expected description request");
        };
        assert!(!format!("{event:?}").contains(SECRET));
        assert!(view.description_succeeded(request.id, &description()));
        assert_eq!(view.devices()[0].label, "UPnP Living Room");
        assert!(!view.description_succeeded(request.id, &description()));
        assert!(view.handle_key(&key("enter")));
        let event = view.events().pop().unwrap();
        let OpenDialogEvent::Validate(ValidationRequest::Source(request)) = event else {
            panic!("expected device validation");
        };
        assert!(request.text.contains("192.0.2.10"));
        assert!(!request.text.contains("token"));
    }

    #[test]
    fn escape_cancels_and_late_results_cannot_reopen() {
        let mut view = OpenDialogView::new();
        view.field.set_text(URL);
        assert!(view.handle_key(&key("enter")));
        assert!(matches!(
            view.events().pop(),
            Some(OpenDialogEvent::Validate(_))
        ));
        assert!(view.events().is_empty());
        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.events(), vec![OpenDialogEvent::Cancel]);
        assert!(matches!(view.network.state(), DialogState::Cancelled));
        assert!(!view.handle_key(&key("escape")));
        assert!(view.events().is_empty());

        let mut network = OpenDialogView::new();
        network.set_mode(InputMode::Smb);
        network.field.set_text(r"\\server\share");
        assert!(network.handle_key(&key("enter")));
        let event = network.events().pop().unwrap();
        let OpenDialogEvent::Validate(ValidationRequest::Source(request)) = event else {
            panic!("expected validation");
        };
        assert!(network.cancel());
        let source = network_source_ui::validate_source(&request.text, request.mode).unwrap();
        assert!(!network.validation_succeeded(request.id, source));
        assert!(!network.validation_failed(request.id, "late failure"));
        assert!(matches!(network.network.state(), DialogState::Cancelled));
    }

    #[test]
    fn text_editing_goes_through_text_edit() {
        let mut view = OpenDialogView::new();
        for character in "https://host.test/a.mp4".chars() {
            assert!(view.handle_key(&key(&character.to_string())));
        }
        assert_eq!(view.field.text(), "https://host.test/a.mp4");
        assert!(view.handle_key(&key("backspace")));
        assert_eq!(view.field.text(), "https://host.test/a.mp");
        assert!(view.handle_key(&key("ctrl-a")));
        assert!(view.field.has_selection());
        assert!(view.handle_key(&key("delete")));
        assert!(view.field.text().is_empty());
        assert!(!view.handle_key(&key("f11")));
    }
}

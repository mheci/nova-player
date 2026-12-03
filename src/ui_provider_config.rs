//! GPUI shell for metadata-provider settings.
//!
//! The view owns only presentation, navigation and a draft; every durable
//! effect is reported as a [`ProviderEvent`] for the host to perform. It never
//! writes settings, reads the credential store or performs a network request.
//! Secrets exist only while the key dialog is being edited: submitting emits
//! the secret once and drops the draft immediately, and no secret is ever
//! rendered, derived or stored in [`ProviderConfigView`].

use gpui::prelude::*;
use gpui::{
    div, px, rgb, rgba, App, ClickEvent, Context, ElementId, FontWeight, Keystroke, Render, Window,
};

use crate::provider_config::{
    validate_key, ArtworkSize, KeyPresence, Provider, ProviderConfig, RateLimitMode, TestErrorKind,
    TestPhase,
};
use crate::text_edit::{self, KeyEdit, TextEditState};

use crate::palette::*;

/// Common language tags offered by the choice row. The host may supply any
/// tag through [`ProviderConfigView::set_language`].
pub const LANGUAGES: [&str; 6] = ["en-US", "fr-FR", "de-DE", "es-ES", "it-IT", "ja-JP"];
const ARTWORK_SIZES: [ArtworkSize; 4] = [
    ArtworkSize::Small,
    ArtworkSize::Medium,
    ArtworkSize::Large,
    ArtworkSize::Original,
];
const RATE_MODES: [RateLimitMode; 2] = [RateLimitMode::Conservative, RateLimitMode::Standard];

/// Effects the host must carry out. `SubmitKey` is the only variant that ever
/// carries a secret; it is emitted once per confirmed dialog entry.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderEvent {
    SetEnabled(Provider, bool),
    SetLanguage(String),
    SetArtworkSize(ArtworkSize),
    SetRateLimitMode(RateLimitMode),
    /// Open the key entry dialog for this provider.
    ConfigureKey(Provider),
    ClearKey(Provider),
    /// One-shot delivery of the entered secret. The view has already dropped
    /// its draft by the time this is queued.
    SubmitKey {
        provider: Provider,
        secret: String,
    },
    TestConnection(Provider),
    Close,
    /// Flags only: the payload can never contain a credential.
    Save(ProviderConfig),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TestState {
    phase: TestPhase,
    error: Option<TestErrorKind>,
}

impl Default for TestState {
    fn default() -> Self {
        Self {
            phase: TestPhase::Idle,
            error: None,
        }
    }
}

struct KeyDialog {
    provider: Provider,
    field: TextEditState,
    error: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Control {
    Enabled(Provider),
    Configure(Provider),
    Clear(Provider),
    Test(Provider),
    Language,
    Artwork,
    RateLimit,
    Save,
    Close,
}

/// GPUI shell around a [`ProviderConfig`] draft and host-fed key presence.
pub struct ProviderConfigView {
    config: ProviderConfig,
    presence: [KeyPresence; 2],
    tests: [TestState; 2],
    events: Vec<ProviderEvent>,
    controls: Vec<Control>,
    focus: usize,
    dialog: Option<KeyDialog>,
}

impl ProviderConfigView {
    pub fn new(config: &ProviderConfig) -> Self {
        let controls = Provider::ALL
            .iter()
            .flat_map(|provider| {
                [
                    Control::Enabled(*provider),
                    Control::Configure(*provider),
                    Control::Clear(*provider),
                    Control::Test(*provider),
                ]
            })
            .chain([
                Control::Language,
                Control::Artwork,
                Control::RateLimit,
                Control::Save,
                Control::Close,
            ])
            .collect();
        Self {
            config: config.clone(),
            presence: [KeyPresence::Missing; 2],
            tests: [TestState::default(); 2],
            events: Vec::new(),
            controls,
            focus: 0,
            dialog: None,
        }
    }

    /// Current draft. Contains flags and test state, never a secret.
    pub fn config(&self) -> &ProviderConfig {
        &self.config
    }

    /// Drain queued host effects in emission order.
    pub fn events(&mut self) -> Vec<ProviderEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn key_presence(&self, provider: Provider) -> KeyPresence {
        self.presence[slot(provider)]
    }

    /// Host-fed credential classifications only; no secret crosses this API.
    pub fn refresh_presence(
        &mut self,
        presence: impl IntoIterator<Item = (Provider, KeyPresence)>,
    ) {
        for (provider, value) in presence {
            self.presence[slot(provider)] = value;
            if !value.is_configured() {
                self.reset_test(provider);
            }
        }
    }

    pub fn test_phase(&self, provider: Provider) -> TestPhase {
        self.tests[slot(provider)].phase
    }

    pub fn test_error(&self, provider: Provider) -> Option<TestErrorKind> {
        self.tests[slot(provider)].error
    }

    /// Provider whose key dialog is open (never the key itself).
    pub fn dialog_provider(&self) -> Option<Provider> {
        self.dialog.as_ref().map(|dialog| dialog.provider)
    }

    /// Only ever bullets and a cursor marker; the secret is not recoverable.
    pub fn masked_secret(&self) -> String {
        let Some(dialog) = &self.dialog else {
            return String::new();
        };
        let text = dialog.field.text();
        let cursor = text[..dialog.field.cursor()].chars().count();
        let total = text.chars().count();
        (0..total)
            .flat_map(|index| {
                let marker = (index == cursor).then_some('|');
                marker.into_iter().chain(std::iter::once('•'))
            })
            .chain((cursor == total).then_some('|'))
            .collect()
    }

    fn focused_control(&self) -> Option<Control> {
        self.controls.get(self.focus).copied()
    }

    pub fn set_enabled(&mut self, provider: Provider, enabled: bool) {
        if self.config.settings(provider).enabled == enabled {
            return;
        }
        self.config.settings_mut(provider).enabled = enabled;
        if !enabled {
            self.reset_test(provider);
        }
        self.push(ProviderEvent::SetEnabled(provider, enabled));
    }

    pub fn set_language(&mut self, language: &str) {
        let language: String = language
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(40)
            .collect();
        if language.is_empty() {
            return;
        }
        for provider in Provider::ALL {
            self.config.settings_mut(provider).language = language.clone();
        }
        self.push(ProviderEvent::SetLanguage(language));
    }

    pub fn set_artwork_size(&mut self, size: ArtworkSize) {
        for provider in Provider::ALL {
            self.config.settings_mut(provider).artwork_size = size;
        }
        self.push(ProviderEvent::SetArtworkSize(size));
    }

    pub fn set_rate_limit(&mut self, mode: RateLimitMode) {
        for provider in Provider::ALL {
            self.config.settings_mut(provider).rate_limit = mode;
        }
        self.push(ProviderEvent::SetRateLimitMode(mode));
    }

    /// Open the in-panel password entry for an enabled provider.
    pub fn configure_key(&mut self, provider: Provider) {
        if !self.config.settings(provider).enabled {
            return;
        }
        self.dialog = Some(KeyDialog {
            provider,
            field: TextEditState::with_limits("API key", 256, 256),
            error: None,
        });
        self.push(ProviderEvent::ConfigureKey(provider));
    }

    pub fn clear_key(&mut self, provider: Provider) {
        self.presence[slot(provider)] = KeyPresence::Missing;
        self.reset_test(provider);
        self.push(ProviderEvent::ClearKey(provider));
    }

    pub fn test_connection(&mut self, provider: Provider) {
        if !self.control_enabled(Control::Test(provider)) {
            return;
        }
        self.tests[slot(provider)] = TestState {
            phase: TestPhase::Testing,
            error: None,
        };
        self.push(ProviderEvent::TestConnection(provider));
    }

    /// Host hook for the start of a caller-driven connection attempt.
    pub fn set_testing(&mut self, provider: Provider) {
        self.tests[slot(provider)] = TestState {
            phase: TestPhase::Testing,
            error: None,
        };
    }

    /// Host hook for a completed attempt. Late results while idle are ignored.
    pub fn finish_test(&mut self, provider: Provider, result: Result<(), TestErrorKind>) {
        if self.test_phase(provider) != TestPhase::Testing {
            return;
        }
        self.tests[slot(provider)] = match result {
            Ok(()) => TestState {
                phase: TestPhase::Ok,
                error: None,
            },
            Err(error) => TestState {
                phase: TestPhase::Failed,
                error: Some(error),
            },
        };
    }

    pub fn reset_test(&mut self, provider: Provider) {
        self.tests[slot(provider)] = TestState::default();
    }

    /// Cancel the password entry without keeping any typed value.
    pub fn cancel_key(&mut self) {
        self.dialog = None;
    }

    /// Submit the typed secret once. Shape errors keep the dialog open without
    /// echoing the rejected text; a valid secret is moved into the event and
    /// the view state is dropped before returning.
    pub fn submit_key(&mut self) -> bool {
        let Some(dialog) = self.dialog.as_ref() else {
            return false;
        };
        let provider = dialog.provider;
        let secret = dialog.field.text().to_owned();
        if validate_key(provider, &secret).is_err() {
            self.dialog.as_mut().unwrap().error = Some("Key has an invalid format");
            return false;
        }
        self.dialog = None;
        self.push(ProviderEvent::SubmitKey { provider, secret });
        true
    }

    /// Queue the flag-only payload. A pending secret dialog blocks the save.
    pub fn save(&mut self) -> bool {
        if self.dialog.is_some() {
            return false;
        }
        self.push(ProviderEvent::Save(self.config.clone()));
        true
    }

    pub fn request_close(&mut self) {
        self.cancel_key();
        self.push(ProviderEvent::Close);
    }

    /// `true` means the panel consumed the key and the host must not dispatch it.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        let key = keystroke.key.as_str();
        if self.dialog.is_some() {
            match key {
                "escape" | "esc" => {
                    self.cancel_key();
                    return true;
                }
                "enter" | "return" => {
                    self.submit_key();
                    return true;
                }
                "up" | "down" | "pageup" | "pagedown" => return true,
                _ => {
                    let edit = text_edit::key_edit(
                        &search_key(keystroke),
                        keystroke.modifiers.control,
                        keystroke.modifiers.shift,
                    );
                    if matches!(
                        edit,
                        KeyEdit::None | KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste
                    ) || keystroke.modifiers.alt
                        || keystroke.modifiers.platform
                    {
                        return true;
                    }
                    if let Some(dialog) = &mut self.dialog {
                        dialog.field.apply(edit, "");
                        dialog.error = None;
                    }
                    return true;
                }
            }
        }

        if key == "tab" {
            self.focus = self.next_focus(if keystroke.modifiers.shift { -1 } else { 1 });
            return true;
        }
        match key {
            "up" => self.focus = self.next_focus(-1),
            "down" => self.focus = self.next_focus(1),
            "left" => self.activate_focused(-1),
            "right" | "enter" | "return" | "space" => self.activate_focused(1),
            "escape" | "esc" => self.request_close(),
            _ => return false,
        }
        true
    }

    fn push(&mut self, event: ProviderEvent) {
        self.events.push(event);
    }

    fn next_focus(&mut self, step: i32) -> usize {
        let count = self.controls.len() as i32;
        (self.focus as i32 + step).rem_euclid(count) as usize
    }

    fn activate_focused(&mut self, step: i32) {
        let Some(control) = self.focused_control() else {
            return;
        };
        if !self.control_enabled(control) {
            return;
        }
        match control {
            Control::Enabled(provider) => {
                let enabled = self.config.settings(provider).enabled;
                self.set_enabled(provider, !enabled);
            }
            Control::Configure(provider) => self.configure_key(provider),
            Control::Clear(provider) => self.clear_key(provider),
            Control::Test(provider) => self.test_connection(provider),
            Control::Language => {
                let current = self.config.tmdb.language.clone();
                let index = LANGUAGES
                    .iter()
                    .position(|value| *value == current)
                    .unwrap_or(0) as i32;
                let next = (index + step).rem_euclid(LANGUAGES.len() as i32) as usize;
                self.set_language(LANGUAGES[next]);
            }
            Control::Artwork => {
                let current = self.config.tmdb.artwork_size;
                let index = ARTWORK_SIZES
                    .iter()
                    .position(|v| *v == current)
                    .unwrap_or(0) as i32;
                let next = (index + step).rem_euclid(ARTWORK_SIZES.len() as i32) as usize;
                self.set_artwork_size(ARTWORK_SIZES[next]);
            }
            Control::RateLimit => {
                let current = self.config.tmdb.rate_limit;
                let index = RATE_MODES.iter().position(|v| *v == current).unwrap_or(0) as i32;
                let next = (index + step).rem_euclid(RATE_MODES.len() as i32) as usize;
                self.set_rate_limit(RATE_MODES[next]);
            }
            Control::Save => {
                self.save();
            }
            Control::Close => self.request_close(),
        }
    }

    fn control_enabled(&self, control: Control) -> bool {
        match control {
            Control::Enabled(_)
            | Control::Language
            | Control::Artwork
            | Control::RateLimit
            | Control::Save
            | Control::Close => true,
            Control::Configure(provider) => self.config.settings(provider).enabled,
            Control::Clear(provider) => self.key_presence(provider) != KeyPresence::Missing,
            Control::Test(provider) => {
                self.config.settings(provider).enabled
                    && self.key_presence(provider) == KeyPresence::Configured
                    && self.test_phase(provider) != TestPhase::Testing
            }
        }
    }

    fn row(
        &self,
        id: String,
        label: &'static str,
        focused: bool,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(ElementId::Name(id.into()))
            .min_h(px(42.0))
            .px(px(8.0))
            .border_b_1()
            .border_color(rgb(SURFACE_ALT))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .bg(if focused {
                rgb(SURFACE_ALT)
            } else {
                rgb(SURFACE)
            })
            .child(div().text_size(px(12.0)).child(label))
            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| cx.notify()))
    }

    fn toggle_row(
        &self,
        provider: Provider,
        focused: bool,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let on = self.config.settings(provider).enabled;
        self.row(
            format!("provider-enabled-{}", provider.label()),
            "Enable provider",
            focused,
            cx,
        )
        .child(
            div()
                .id(ElementId::Name(
                    format!("provider-enable-{}", provider.label()).into(),
                ))
                .w(px(36.0))
                .h(px(20.0))
                .rounded_full()
                .bg(if on {
                    rgb(ACCENT)
                } else {
                    rgb(SURFACE_DISABLED)
                })
                .p(px(2.0))
                .flex()
                .items_center()
                .when(on, |this| this.justify_end())
                .child(
                    div()
                        .size(px(16.0))
                        .rounded_full()
                        .bg(if on { rgb(BG) } else { rgb(TEXT) }),
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.set_enabled(provider, !on);
                    cx.notify();
                })),
        )
    }

    fn key_row(
        &self,
        provider: Provider,
        focused: bool,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let presence = self.key_presence(provider);
        let presence_label = match presence {
            KeyPresence::Configured => "Configured",
            KeyPresence::Missing => "Missing",
            KeyPresence::InvalidFormat => "Invalid",
        };
        let configured = presence.is_configured();
        self.row(
            format!("provider-key-{}", provider.label()),
            "API key",
            focused,
            cx,
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(if configured {
                            rgb(ACCENT_TEXT)
                        } else if presence == KeyPresence::InvalidFormat {
                            rgb(DANGER)
                        } else {
                            rgb(TEXT_DIM)
                        })
                        .child(presence_label),
                )
                .child(self.button(
                    format!("provider-configure-{}", provider.label()),
                    if configured { "Change" } else { "Configure" },
                    false,
                    self.control_enabled(Control::Configure(provider)),
                    cx,
                    move |this, _| this.configure_key(provider),
                ))
                .child(self.button(
                    format!("provider-clear-{}", provider.label()),
                    "Clear",
                    false,
                    self.control_enabled(Control::Clear(provider)),
                    cx,
                    move |this, _| this.clear_key(provider),
                )),
        )
    }

    fn test_row(
        &self,
        provider: Provider,
        focused: bool,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let status = match self.test_phase(provider) {
            TestPhase::Idle => "Not tested".to_owned(),
            TestPhase::Testing => "Testing…".to_owned(),
            TestPhase::Ok => "Connected".to_owned(),
            TestPhase::Failed => self
                .test_error(provider)
                .map(|error| format!("Failed: {}", error.label()))
                .unwrap_or_else(|| "Failed".to_owned()),
        };
        let failed = self.test_phase(provider) == TestPhase::Failed;
        self.row(
            format!("provider-test-{}", provider.label()),
            "Connection",
            focused,
            cx,
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(if failed {
                            rgb(DANGER)
                        } else if self.test_phase(provider) == TestPhase::Ok {
                            rgb(ACCENT_TEXT)
                        } else {
                            rgb(TEXT_DIM)
                        })
                        .child(status),
                )
                .child(self.button(
                    format!("provider-test-button-{}", provider.label()),
                    "Test connection",
                    false,
                    self.control_enabled(Control::Test(provider)),
                    cx,
                    move |this, _| this.test_connection(provider),
                )),
        )
    }

    fn choice_row(
        &self,
        id: &'static str,
        label: &'static str,
        value: String,
        control: Control,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let focused = self.focused_control() == Some(control);
        self.row(format!("provider-{id}"), label, focused, cx)
            .child(
                div()
                    .id(ElementId::Name(format!("provider-{id}-choice").into()))
                    .h(px(26.0))
                    .px(px(10.0))
                    .rounded_md()
                    .bg(rgb(SURFACE_ALT))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .child(div().text_size(px(11.5)).child(value))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.focus = this
                            .controls
                            .iter()
                            .position(|item| *item == control)
                            .unwrap_or(0);
                        this.activate_focused(1);
                        cx.notify();
                    })),
            )
    }

    fn provider_section(&self, provider: Provider, cx: &Context<Self>) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .pt(px(14.0))
                    .pb(px(4.0))
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(provider.label()),
            )
            .child(self.toggle_row(
                provider,
                self.focused_control() == Some(Control::Enabled(provider)),
                cx,
            ))
            .child(self.key_row(
                provider,
                self.focused_control() == Some(Control::Configure(provider))
                    || self.focused_control() == Some(Control::Clear(provider)),
                cx,
            ))
            .child(self.test_row(
                provider,
                self.focused_control() == Some(Control::Test(provider)),
                cx,
            ))
    }

    fn key_dialog_layer(&self, cx: &Context<Self>) -> gpui::AnyElement {
        let Some(dialog) = &self.dialog else {
            return div().into_any_element();
        };
        let provider = dialog.provider;
        let error = dialog.error;
        let card = div()
            .occlude()
            .w(px(420.0))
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
                    .py(px(14.0))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(format!("Configure {} API key", provider.label())),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(TEXT_DIM))
                            .child("Stored for this Windows user; never shown again."),
                    ),
            )
            .child(
                div()
                    .px(px(18.0))
                    .py(px(14.0))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(div().text_size(px(11.5)).child("API key"))
                    .child(
                        div()
                            .h(px(32.0))
                            .px(px(10.0))
                            .rounded_md()
                            .bg(rgb(SURFACE_ALT))
                            .border_1()
                            .border_color(rgb(ACCENT))
                            .flex()
                            .items_center()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(12.0))
                            .child(self.masked_secret()),
                    )
                    .when_some(error, |this, message| {
                        this.child(
                            div()
                                .text_size(px(10.5))
                                .text_color(rgb(DANGER))
                                .child(message),
                        )
                    }),
            )
            .child(
                div()
                    .px(px(18.0))
                    .py(px(12.0))
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .child(self.button(
                        "provider-key-cancel".into(),
                        "Cancel",
                        false,
                        true,
                        cx,
                        |this, _| this.cancel_key(),
                    ))
                    .child(self.button(
                        "provider-key-submit".into(),
                        "Save key",
                        true,
                        true,
                        cx,
                        |this, _| {
                            this.submit_key();
                        },
                    )),
            );
        div()
            .absolute()
            .inset_0()
            .bg(rgba(0x000000b4))
            .flex()
            .items_center()
            .justify_center()
            .child(card)
            .into_any_element()
    }

    fn button(
        &self,
        id: String,
        label: &'static str,
        accent: bool,
        enabled: bool,
        cx: &Context<Self>,
        on_click: impl Fn(&mut Self, &mut App) + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        let button = div()
            .id(ElementId::Name(id.into()))
            .h(px(24.0))
            .px(px(10.0))
            .rounded_md()
            .bg(if !enabled {
                rgb(SURFACE_DISABLED)
            } else if accent {
                rgb(ACCENT)
            } else {
                rgb(SURFACE_ALT)
            })
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(11.0))
            .text_color(if !enabled {
                rgb(MUTED)
            } else if accent {
                rgb(ON_ACCENT)
            } else {
                rgb(TEXT)
            })
            .child(label);
        if enabled {
            button
                .cursor_pointer()
                .hover(|style| {
                    style
                        .bg(if accent {
                            rgb(ACCENT_HOVER)
                        } else {
                            rgb(SURFACE_HOVER)
                        })
                        .text_color(if accent { rgb(ON_ACCENT) } else { rgb(TEXT) })
                })
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    on_click(this, cx);
                    cx.notify();
                }))
        } else {
            button
        }
    }
}

impl Render for ProviderConfigView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .font_family("Geist")
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(16.0))
                    .py(px(12.0))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .flex_shrink_0()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(16.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Metadata providers"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(rgb(TEXT_DIM))
                                    .child("Opt-in enrichment · local data stays authoritative"),
                            ),
                    )
                    .child(self.button(
                        "provider-close".into(),
                        "Close",
                        false,
                        true,
                        cx,
                        |this, _| this.request_close(),
                    )),
            )
            .child(
                div()
                    .id("provider-config-scroll")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .px(px(16.0))
                    .pb(px(14.0))
                    .child(self.provider_section(Provider::Tmdb, cx))
                    .child(self.provider_section(Provider::Tvdb, cx))
                    .child(
                        div()
                            .pt(px(14.0))
                            .pb(px(4.0))
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Preferences"),
                    )
                    .child(self.choice_row(
                        "language",
                        "Language",
                        self.config.tmdb.language.clone(),
                        Control::Language,
                        cx,
                    ))
                    .child(self.choice_row(
                        "artwork",
                        "Artwork size",
                        self.config.tmdb.artwork_size.label().to_owned(),
                        Control::Artwork,
                        cx,
                    ))
                    .child(self.choice_row(
                        "rate",
                        "Rate limit",
                        format!(
                            "{} requests/s",
                            self.config.tmdb.rate_limit.max_requests_per_second()
                        ),
                        Control::RateLimit,
                        cx,
                    ))
                    .child(
                        div()
                            .pt(px(14.0))
                            .pb(px(4.0))
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Precedence"),
                    )
                    .child(
                        div()
                            .py(px(8.0))
                            .text_size(px(11.0))
                            .text_color(rgb(TEXT_DIM))
                            .child(
                                "Manual pins win. Local NFO, tags and filename values beat \
                                 provider values. Providers fill gaps only, and an automatic \
                                 refresh never overwrites a pinned or local field.",
                            ),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(16.0))
                    .py(px(10.0))
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(TEXT_DIM))
                            .child("Tab moves focus · Enter activates · Esc closes"),
                    )
                    .child(self.button(
                        "provider-save".into(),
                        "Save",
                        true,
                        self.dialog.is_none(),
                        cx,
                        |this, _| {
                            this.save();
                        },
                    )),
            )
            .when(self.dialog.is_some(), |this| {
                this.child(self.key_dialog_layer(cx))
            })
    }
}

fn slot(provider: Provider) -> usize {
    match provider {
        Provider::Tmdb => 0,
        Provider::Tvdb => 1,
    }
}

fn search_key(keystroke: &Keystroke) -> String {
    if keystroke.modifiers.control || keystroke.modifiers.alt || keystroke.modifiers.platform {
        return keystroke.key.clone();
    }
    if let Some(text) = keystroke
        .key_char
        .as_deref()
        .filter(|text| text.chars().count() == 1)
    {
        return text.to_owned();
    }
    // Synthetic keystrokes (Keystroke::parse) carry shift separately.
    if keystroke.key.chars().count() == 1 {
        let ch = keystroke.key.chars().next().unwrap();
        return if keystroke.modifiers.shift {
            ch.to_ascii_uppercase().to_string()
        } else {
            ch.to_string()
        };
    }
    keystroke.key.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "S3cr3t-TMDB-key-that-must-never-leak";

    fn view() -> ProviderConfigView {
        ProviderConfigView::new(&ProviderConfig::default())
    }

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn enabled_with_key() -> ProviderConfigView {
        let mut view = view();
        view.set_enabled(Provider::Tmdb, true);
        view.refresh_presence([(Provider::Tmdb, KeyPresence::Configured)]);
        let _ = view.events();
        view
    }

    #[test]
    fn toggles_and_choices_emit_events_and_update_both_providers() {
        let mut view = view();
        view.set_enabled(Provider::Tmdb, true);
        view.set_enabled(Provider::Tvdb, true);
        view.set_language("fr-FR");
        view.set_artwork_size(ArtworkSize::Large);
        view.set_rate_limit(RateLimitMode::Standard);
        assert_eq!(
            view.events(),
            vec![
                ProviderEvent::SetEnabled(Provider::Tmdb, true),
                ProviderEvent::SetEnabled(Provider::Tvdb, true),
                ProviderEvent::SetLanguage("fr-FR".into()),
                ProviderEvent::SetArtworkSize(ArtworkSize::Large),
                ProviderEvent::SetRateLimitMode(RateLimitMode::Standard),
            ]
        );
        for provider in Provider::ALL {
            let settings = view.config().settings(provider);
            assert!(settings.enabled);
            assert_eq!(settings.language, "fr-FR");
            assert_eq!(settings.artwork_size, ArtworkSize::Large);
            assert_eq!(settings.rate_limit, RateLimitMode::Standard);
        }
        view.set_enabled(Provider::Tmdb, false);
        assert_eq!(view.test_phase(Provider::Tmdb), TestPhase::Idle);
    }

    #[test]
    fn keyboard_navigation_tabs_activates_and_closes() {
        let mut view = view();
        assert_eq!(
            view.focused_control(),
            Some(Control::Enabled(Provider::Tmdb))
        );
        assert!(view.handle_key(&key("tab")));
        assert_eq!(
            view.focused_control(),
            Some(Control::Configure(Provider::Tmdb))
        );
        assert!(view.handle_key(&key("shift-tab")));
        assert_eq!(
            view.focused_control(),
            Some(Control::Enabled(Provider::Tmdb))
        );
        assert!(view.handle_key(&key("enter")));
        assert!(view.config().tmdb.enabled);
        assert!(view.handle_key(&key("down")));
        assert_eq!(
            view.focused_control(),
            Some(Control::Configure(Provider::Tmdb))
        );
        assert!(view.handle_key(&key("enter")));
        assert_eq!(view.dialog_provider(), Some(Provider::Tmdb));
        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.dialog_provider(), None);
        assert!(view.handle_key(&key("escape")));
        assert!(matches!(view.events().pop(), Some(ProviderEvent::Close)));
    }

    #[test]
    fn key_presence_states_drive_labels_and_disabled_actions() {
        let mut view = view();
        assert_eq!(view.key_presence(Provider::Tmdb), KeyPresence::Missing);
        assert!(!view.config().tmdb.enabled);
        view.configure_key(Provider::Tmdb);
        assert_eq!(
            view.dialog_provider(),
            None,
            "disabled provider cannot configure"
        );

        view.set_enabled(Provider::Tmdb, true);
        assert!(view.control_enabled(Control::Configure(Provider::Tmdb)));
        view.refresh_presence([(Provider::Tmdb, KeyPresence::InvalidFormat)]);
        assert_eq!(
            view.key_presence(Provider::Tmdb),
            KeyPresence::InvalidFormat
        );
        view.test_connection(Provider::Tmdb);
        assert_eq!(
            view.test_phase(Provider::Tmdb),
            TestPhase::Idle,
            "invalid key blocks test"
        );

        view.refresh_presence([(Provider::Tmdb, KeyPresence::Configured)]);
        view.test_connection(Provider::Tmdb);
        assert_eq!(view.test_phase(Provider::Tmdb), TestPhase::Testing);
        view.clear_key(Provider::Tmdb);
        assert_eq!(view.key_presence(Provider::Tmdb), KeyPresence::Missing);
        assert_eq!(view.test_phase(Provider::Tmdb), TestPhase::Idle);
    }

    #[test]
    fn key_dialog_masks_edits_submits_once_and_clears_the_draft() {
        let mut view = enabled_with_key();
        view.configure_key(Provider::Tmdb);
        for c in SECRET.chars() {
            assert!(view.handle_key(&key(&c.to_string())));
        }
        let masked = view.masked_secret();
        assert!(!masked.contains(SECRET));
        assert_eq!(
            masked.chars().filter(|c| *c == '•').count(),
            SECRET.chars().count()
        );

        assert!(view.submit_key());
        assert_eq!(view.dialog_provider(), None);
        assert!(view.masked_secret().is_empty());
        let events = view.events();
        assert!(events.contains(&ProviderEvent::SubmitKey {
            provider: Provider::Tmdb,
            secret: SECRET.into(),
        }));
        let submissions = events
            .iter()
            .filter(|event| matches!(event, ProviderEvent::SubmitKey { .. }))
            .count();
        assert_eq!(submissions, 1);
    }

    #[test]
    fn invalid_secret_is_not_submitted_and_is_never_echoed() {
        let mut view = enabled_with_key();
        view.configure_key(Provider::Tmdb);
        for c in "bad!".chars() {
            view.handle_key(&key(&c.to_string()));
        }
        assert!(!view.submit_key());
        assert_eq!(view.dialog_provider(), Some(Provider::Tmdb));
        assert!(view
            .events()
            .iter()
            .all(|event| !matches!(event, ProviderEvent::SubmitKey { .. })));
        view.cancel_key();
        assert_eq!(view.dialog_provider(), None);
    }

    #[test]
    fn test_results_transition_and_late_results_are_ignored() {
        let mut view = enabled_with_key();
        view.test_connection(Provider::Tmdb);
        assert!(matches!(
            view.events().pop(),
            Some(ProviderEvent::TestConnection(Provider::Tmdb))
        ));
        view.finish_test(Provider::Tmdb, Ok(()));
        assert_eq!(view.test_phase(Provider::Tmdb), TestPhase::Ok);
        assert_eq!(view.test_error(Provider::Tmdb), None);

        view.set_testing(Provider::Tmdb);
        view.finish_test(Provider::Tmdb, Err(TestErrorKind::Auth));
        assert_eq!(view.test_phase(Provider::Tmdb), TestPhase::Failed);
        assert_eq!(view.test_error(Provider::Tmdb), Some(TestErrorKind::Auth));

        view.reset_test(Provider::Tmdb);
        view.finish_test(Provider::Tmdb, Ok(()));
        assert_eq!(view.test_phase(Provider::Tmdb), TestPhase::Idle);
    }

    #[test]
    fn save_payload_excludes_secrets() {
        let mut view = enabled_with_key();
        view.configure_key(Provider::Tmdb);
        for c in SECRET.chars() {
            view.handle_key(&key(&c.to_string()));
        }
        assert!(!view.save(), "a pending secret dialog blocks save");
        assert!(view.submit_key());

        assert!(view.save());
        let events = view.events();
        let Some(ProviderEvent::Save(config)) = events.last() else {
            panic!("expected Save, got {events:?}");
        };
        let json = serde_json::to_string(config).unwrap();
        assert!(!json.contains(SECRET));
        assert!(!json.contains("secret"));
        assert!(!json.contains("api_key"));
        assert!(config.tmdb.enabled);
    }
}

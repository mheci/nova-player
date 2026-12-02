//! Standalone GPUI credential prompt.
//!
//! The host feeds a [`PendingPrompt`] and drains [`AuthEvent`]s; this module
//! never touches a credential store, the network or playback state. The
//! password is cleared as soon as an event is emitted, and neither the event
//! nor the view state prints it in `Debug` output.

use std::fmt;

use gpui::prelude::*;
use gpui::{
    div, px, relative, rgb, rgba, ClickEvent, Context, ElementId, FocusHandle, Focusable,
    FontWeight, Keystroke, Render, Window,
};

use crate::network_auth::PendingPrompt;
use crate::text_edit::{self, KeyEdit, TextEditState};

const SURFACE: u32 = 0x1f1f1f;
const FIELD_SURFACE: u32 = 0x262626;
const BORDER: u32 = 0x333333;
const TEXT: u32 = 0xfafafa;
const MUTED: u32 = 0x9a9a9a;
const ACCENT: u32 = 0xfafafa;
const ERROR: u32 = 0xff9aa2;
const FONT: &str = "Geist";
const MASK: char = '•';
const MAX_ERROR_CHARS: usize = 160;

/// Host effects. The only copy of the plaintext is the event itself.
#[derive(Clone, PartialEq, Eq)]
pub enum AuthEvent {
    Submit {
        username: String,
        password: String,
        remember: bool,
    },
    Cancel,
}

impl fmt::Debug for AuthEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Submit { remember, .. } => f
                .debug_struct("Submit")
                .field("username", &"<redacted>")
                .field("password", &"<redacted>")
                .field("remember", remember)
                .finish(),
            Self::Cancel => f.write_str("Cancel"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Username,
    Password,
    Remember,
    Submit,
    Cancel,
}

impl Field {
    const ALL: [Self; 5] = [
        Self::Username,
        Self::Password,
        Self::Remember,
        Self::Submit,
        Self::Cancel,
    ];

    fn advance(self, step: isize) -> Self {
        let index = Self::ALL
            .iter()
            .position(|field| *field == self)
            .unwrap_or(0) as isize;
        Self::ALL[(index + step).rem_euclid(Self::ALL.len() as isize) as usize]
    }
}

/// UI-free prompt state: two text fields, focus, validation error and events.
/// Host code can drive and inspect it without a GPU context.
pub struct AuthPromptState {
    prompt: Option<PendingPrompt>,
    username: TextEditState,
    password: TextEditState,
    focus: Field,
    error: Option<String>,
    events: Vec<AuthEvent>,
}

impl Default for AuthPromptState {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for AuthPromptState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthPromptState")
            .field("visible", &self.visible())
            .field("scheme", &self.prompt.as_ref().map(|prompt| prompt.scheme))
            .field("attempts_remaining", &self.attempts_remaining())
            .field("focus", &self.focus)
            .field("username_chars", &self.username.text().chars().count())
            .field("password_chars", &self.password.text().chars().count())
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl AuthPromptState {
    pub fn new() -> Self {
        Self {
            prompt: None,
            username: TextEditState::with_limits("Username", 256, 256),
            password: TextEditState::with_limits("Password", 4096, 512),
            focus: Field::Username,
            error: None,
            events: Vec::new(),
        }
    }

    /// Surface a fresh challenge: both fields start empty and focus the user name.
    pub fn show(&mut self, pending: &PendingPrompt) {
        self.prompt = Some(pending.clone());
        self.username.clear();
        self.password.clear();
        self.focus = Field::Username;
        self.error = None;
    }

    pub fn visible(&self) -> bool {
        self.prompt.is_some()
    }

    pub fn prompt(&self) -> Option<&PendingPrompt> {
        self.prompt.as_ref()
    }

    pub fn attempts_remaining(&self) -> Option<u8> {
        self.prompt.as_ref().map(|prompt| prompt.attempts_remaining)
    }

    pub fn remember_device(&self) -> bool {
        self.prompt
            .as_ref()
            .is_some_and(|prompt| prompt.remember_device)
    }

    pub fn username_text(&self) -> &str {
        self.username.text()
    }

    /// Drawn in place of the password; plaintext is never rendered.
    pub fn masked_password(&self) -> String {
        std::iter::repeat_n(MASK, self.password.text().chars().count()).collect()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Host feeds a classified failure message; control characters are dropped.
    pub fn set_error(&mut self, message: &str) {
        self.error = Some(bounded(message));
    }

    pub fn focus_index(&self) -> usize {
        Field::ALL
            .iter()
            .position(|field| *field == self.focus)
            .unwrap_or(0)
    }

    /// Drain queued host effects in emission order.
    pub fn events(&mut self) -> Vec<AuthEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn toggle_remember(&mut self) -> bool {
        let Some(prompt) = self.prompt.as_mut() else {
            return false;
        };
        prompt.remember_device = !prompt.remember_device;
        true
    }

    fn focus_field(&mut self, field: Field) {
        self.focus = field;
    }

    /// Validate and emit one `Submit`. The password is cleared in the same
    /// call, before the host can drain the event.
    pub fn submit(&mut self) -> bool {
        if !self.visible() {
            return false;
        }
        let username = self.username.text().to_owned();
        if username.is_empty() || self.password.text().is_empty() {
            self.error = Some("Enter both a username and a password.".to_owned());
            return true;
        }
        let Some(prompt) = self.prompt.take() else {
            return false;
        };
        let password = self.password.text().to_owned();
        self.password.clear();
        self.error = None;
        self.events.push(AuthEvent::Submit {
            username,
            password,
            remember: prompt.remember_device,
        });
        true
    }

    /// Emit one `Cancel` and clear the draft. Repeated cancels are no-ops.
    pub fn cancel(&mut self) -> bool {
        if self.prompt.take().is_none() {
            return false;
        }
        self.password.clear();
        self.error = None;
        self.events.push(AuthEvent::Cancel);
        true
    }

    /// Tab walks user name, password, remember, submit, cancel. Enter submits,
    /// Escape cancels, Space activates the focused control. Text keys are
    /// routed to `text_edit` only while a text field has focus.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        if !self.visible() {
            return false;
        }
        let key = keystroke.key.as_str();
        let ctrl = keystroke.modifiers.control
            && !keystroke.modifiers.alt
            && !keystroke.modifiers.platform;
        let shift = keystroke.modifiers.shift;
        if keystroke.modifiers.alt || keystroke.modifiers.platform {
            return false;
        }
        match key {
            "tab" => {
                self.focus = self.focus.advance(if shift { -1 } else { 1 });
                return true;
            }
            "enter" | "return" if !ctrl => {
                return self.submit();
            }
            "escape" | "esc" => {
                return self.cancel();
            }
            "space" if !matches!(self.focus, Field::Username | Field::Password) && !ctrl => {
                return self.activate_focused();
            }
            _ => {}
        }
        if !matches!(self.focus, Field::Username | Field::Password) {
            return false;
        }
        let edit = text_edit::key_edit(&edit_key(keystroke), ctrl, shift);
        if matches!(
            edit,
            KeyEdit::None | KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste
        ) {
            return false;
        }
        let field = if self.focus == Field::Username {
            &mut self.username
        } else {
            &mut self.password
        };
        field.apply(edit, "");
        self.error = None;
        true
    }

    fn activate_focused(&mut self) -> bool {
        match self.focus {
            Field::Remember => self.toggle_remember(),
            Field::Submit => self.submit(),
            Field::Cancel => self.cancel(),
            Field::Username | Field::Password => false,
        }
    }
}

fn bounded(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    cleaned.trim().chars().take(MAX_ERROR_CHARS).collect()
}

/// Use the produced character for typing, otherwise the logical key name.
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

/// GPUI shell around [`AuthPromptState`]. The host focuses the view, feeds a
/// challenge with `show`, and drains `events` each frame.
pub struct AuthPromptView {
    state: AuthPromptState,
    focus: FocusHandle,
}

impl Focusable for AuthPromptView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl fmt::Debug for AuthPromptView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthPromptView")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl AuthPromptView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            state: AuthPromptState::new(),
            focus: cx.focus_handle(),
        }
    }

    pub fn focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub fn state(&self) -> &AuthPromptState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut AuthPromptState {
        &mut self.state
    }

    pub fn events(&mut self) -> Vec<AuthEvent> {
        self.state.events()
    }

    pub fn show(&mut self, pending: &PendingPrompt) {
        self.state.show(pending);
    }

    pub fn set_error(&mut self, message: &str) {
        self.state.set_error(message);
    }

    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        self.state.handle_key(keystroke)
    }

    pub fn submit(&mut self) -> bool {
        self.state.submit()
    }

    pub fn cancel(&mut self) -> bool {
        self.state.cancel()
    }

    fn focused(&self, field: Field) -> bool {
        self.state.focus == field
    }
}

impl Render for AuthPromptView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(prompt) = self.state.prompt().cloned() else {
            return div().into_any_element();
        };
        let scheme = prompt.scheme.as_str();
        let method = prompt.method.as_str();
        let host = prompt.display_host;
        let realm = prompt.realm_hint.unwrap_or_else(|| method.to_owned());
        let attempts = prompt.attempts_remaining;
        let remember = prompt.remember_device;
        let username = self.state.username_text().to_owned();
        let password = self.state.masked_password();
        let error = self.state.error().map(str::to_owned);

        div()
            .id("auth-prompt-backdrop")
            .absolute()
            .inset_0()
            .bg(rgba(0x000000b4))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .id("auth-prompt-card")
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                        if this.handle_key(&event.keystroke) {
                            cx.notify();
                        }
                    }))
                    .occlude()
                    .w(px(460.0))
                    .max_h(relative(0.86))
                    .bg(rgb(SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .rounded_lg()
                    .shadow_lg()
                    .font_family(FONT)
                    .text_color(rgb(TEXT))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px(px(18.0))
                            .pt(px(16.0))
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(format!("Authentication required · {scheme}")),
                    )
                    .child(
                        div()
                            .px(px(18.0))
                            .pt(px(8.0))
                            .text_size(px(11.5))
                            .child(host),
                    )
                    .child(
                        div()
                            .px(px(18.0))
                            .pt(px(4.0))
                            .text_size(px(10.5))
                            .text_color(rgb(MUTED))
                            .child(format!("Realm: {realm} · {attempts} attempts remaining")),
                    )
                    .child(self.field(
                        "auth-prompt-username",
                        if username.is_empty() {
                            "Username"
                        } else {
                            &username
                        },
                        !username.is_empty(),
                        self.focused(Field::Username),
                        Field::Username,
                        cx,
                    ))
                    .child(self.field(
                        "auth-prompt-password",
                        if password.is_empty() {
                            "Password"
                        } else {
                            &password
                        },
                        !password.is_empty(),
                        self.focused(Field::Password),
                        Field::Password,
                        cx,
                    ))
                    .child(
                        div()
                            .id("auth-prompt-remember")
                            .mx(px(18.0))
                            .mt(px(2.0))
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
                                    .text_color(if remember { rgb(0x141414) } else { rgb(TEXT) })
                                    .child(if remember { "✓" } else { "" }),
                            )
                            .child("Remember on this device")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.state.toggle_remember();
                                cx.notify();
                            })),
                    )
                    .when_some(error, |this, error| {
                        this.child(
                            div()
                                .px(px(18.0))
                                .pt(px(8.0))
                                .text_size(px(11.0))
                                .text_color(rgb(ERROR))
                                .child(error),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(8.0))
                            .px(px(18.0))
                            .py(px(14.0))
                            .child(self.button(
                                "auth-prompt-cancel",
                                "Cancel",
                                self.focused(Field::Cancel),
                                cx,
                                |this| {
                                    this.cancel();
                                },
                            ))
                            .child(self.button(
                                "auth-prompt-submit",
                                "Sign in",
                                self.focused(Field::Submit),
                                cx,
                                |this| {
                                    this.submit();
                                },
                            )),
                    ),
            )
            .into_any_element()
    }
}

impl AuthPromptView {
    fn field(
        &self,
        id: &'static str,
        value: &str,
        filled: bool,
        focused: bool,
        target: Field,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(ElementId::Name(id.into()))
            .mx(px(18.0))
            .mt(px(10.0))
            .h(px(32.0))
            .px(px(10.0))
            .rounded_md()
            .bg(rgb(FIELD_SURFACE))
            .border_1()
            .border_color(if focused { rgb(ACCENT) } else { rgb(BORDER) })
            .flex()
            .items_center()
            .text_size(px(11.5))
            .text_color(if filled { rgb(TEXT) } else { rgb(MUTED) })
            .child(value.to_owned())
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.state.focus_field(target);
                cx.notify();
            }))
    }

    fn button(
        &self,
        id: &'static str,
        label: &'static str,
        focused: bool,
        cx: &Context<Self>,
        on_click: impl Fn(&mut Self) + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(ElementId::Name(id.into()))
            .h(px(30.0))
            .px(px(14.0))
            .rounded_md()
            .bg(if focused {
                rgb(0x2e2e2e)
            } else {
                rgb(0x2a2a2a)
            })
            .border_1()
            .border_color(if focused { rgb(ACCENT) } else { rgb(BORDER) })
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(11.5))
            .text_color(rgb(0xd4d4d4))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(0x343434)).text_color(rgb(0xffffff)))
            .child(label)
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                on_click(this);
                cx.notify();
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network_auth::{AuthMethod, AuthScheme};

    const SECRET: &str = "s3cr3t-top-secret";
    const USER: &str = "alice";

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn type_text(state: &mut AuthPromptState, text: &str) {
        for ch in text.chars() {
            assert!(state.handle_key(&key(&ch.to_string())));
        }
    }

    fn prompt() -> PendingPrompt {
        PendingPrompt {
            scheme: AuthScheme::Webdavs,
            method: AuthMethod::Basic,
            display_host: "webdavs://dav.example.test/…".to_owned(),
            realm_hint: Some("Cameras".to_owned()),
            attempts_remaining: 3,
            remember_device: false,
        }
    }

    fn filled() -> AuthPromptState {
        let mut state = AuthPromptState::new();
        state.show(&prompt());
        type_text(&mut state, USER);
        assert!(state.handle_key(&key("tab")));
        type_text(&mut state, SECRET);
        state
    }

    #[test]
    fn submit_emits_one_event_and_clears_the_password() {
        let mut state = filled();
        assert!(state.handle_key(&key("tab")));
        assert!(state.handle_key(&key("space")));
        assert!(state.remember_device());

        assert!(state.handle_key(&key("enter")));
        assert_eq!(
            state.events(),
            vec![AuthEvent::Submit {
                username: USER.to_owned(),
                password: SECRET.to_owned(),
                remember: true,
            }]
        );
        assert_eq!(state.masked_password(), "");
        assert!(!state.visible());
        assert!(state.events().is_empty(), "one activation, one event");
    }

    #[test]
    fn password_is_masked_and_never_printed() {
        let mut state = filled();
        assert_eq!(state.username_text(), USER);
        assert_eq!(
            state.masked_password(),
            std::iter::repeat_n(MASK, SECRET.chars().count()).collect::<String>()
        );
        for shown in [format!("{state:?}"), format!("{:?}", state.events())] {
            assert!(!shown.contains(SECRET), "{shown}");
        }
        let event = AuthEvent::Submit {
            username: USER.to_owned(),
            password: SECRET.to_owned(),
            remember: false,
        };
        assert!(!format!("{event:?}").contains(SECRET));
        assert!(!format!("{event:?}").contains(USER));
    }

    #[test]
    fn empty_username_or_password_shows_error_without_an_event() {
        let mut state = AuthPromptState::new();
        state.show(&prompt());
        assert!(state.submit());
        let error = state.error().unwrap();
        assert!(
            error.contains("username") && error.contains("password"),
            "{error}"
        );
        assert!(state.events().is_empty());
        assert!(state.visible());

        type_text(&mut state, USER);
        assert!(state.error().is_none(), "editing clears the error");
        assert!(state.submit());
        assert!(state
            .error()
            .is_some_and(|error| error.contains("password")));
        assert!(state.events().is_empty());

        assert!(state.handle_key(&key("tab")));
        type_text(&mut state, "pw");
        assert!(state.handle_key(&key("enter")));
        assert_eq!(
            state.events(),
            vec![AuthEvent::Submit {
                username: USER.to_owned(),
                password: "pw".to_owned(),
                remember: false,
            }]
        );
    }

    #[test]
    fn prompt_shows_scheme_host_realm_and_attempts() {
        let mut state = AuthPromptState::new();
        assert!(!state.visible());
        state.show(&prompt());
        let shown = state.prompt().unwrap().to_string();
        assert!(shown.contains("webdavs"));
        assert!(shown.contains("dav.example.test"));
        assert_eq!(
            state.prompt().unwrap().realm_hint.as_deref(),
            Some("Cameras")
        );
        assert_eq!(state.attempts_remaining(), Some(3));
        assert!(!state.remember_device());

        state.show(&PendingPrompt {
            attempts_remaining: 2,
            remember_device: true,
            ..prompt()
        });
        assert_eq!(state.attempts_remaining(), Some(2));
        assert!(state.remember_device());
        assert_eq!(state.masked_password(), "");
    }

    #[test]
    fn cancel_clears_the_password_and_emits_one_event() {
        let mut state = filled();
        let shown = format!("{state:?}");
        assert!(!shown.contains(SECRET), "{shown}");

        assert!(state.handle_key(&key("escape")));
        assert_eq!(state.events(), vec![AuthEvent::Cancel]);
        assert_eq!(state.masked_password(), "");
        assert!(!state.visible());
        assert!(!state.cancel(), "a second cancel is a no-op");
        assert!(state.events().is_empty());
    }

    #[test]
    fn tab_walks_controls_and_space_activates_them() {
        let mut state = filled();
        assert_eq!(
            state.focus_index(),
            1,
            "typing leaves focus on the password"
        );
        for expected in [2, 3, 4, 0, 1] {
            assert!(state.handle_key(&key("tab")));
            assert_eq!(state.focus_index(), expected);
        }
        assert!(state.handle_key(&key("shift-tab")));
        assert_eq!(state.focus_index(), 0);
        assert!(state.handle_key(&key("shift-tab")));
        assert_eq!(state.focus_index(), 4);

        assert!(state.handle_key(&key("space")));
        assert_eq!(state.events(), vec![AuthEvent::Cancel]);
    }

    #[test]
    fn text_editing_keys_use_text_edit_state() {
        let mut state = AuthPromptState::new();
        state.show(&prompt());
        type_text(&mut state, "abcd");
        assert!(state.handle_key(&key("backspace")));
        assert_eq!(state.username_text(), "abc");
        assert!(state.handle_key(&key("left")));
        assert!(state.handle_key(&key("ctrl-a")));
        assert!(state.handle_key(&key("x")));
        assert_eq!(state.username_text(), "x");
        assert!(
            !state.handle_key(&key("f11")),
            "unknown keys are not consumed"
        );
    }
}

//! Standalone, host-driven GPUI playback error dialog.
//!
//! The view renders a classified [`PlaybackIssue`] or a non-error notice and
//! reports user intent as [`ErrorDialogEvent`]s. It never calls an engine,
//! touches the network, writes the clipboard or changes settings: the host
//! applies each event. Input state (focus, detail disclosure, the ask-once
//! fallback option) lives in [`ErrorDialogState`] so it is testable without a
//! GPU context.

use gpui::prelude::*;
use gpui::{
    div, px, rgb, rgba, ClickEvent, Context, ElementId, FocusHandle, Focusable, FontWeight,
    Keystroke, Render, Window,
};

use crate::diagnostics_bundle::redact_text;
use crate::playback_errors::{IssueSeverity, PlaybackIssue, RecoveryAction, MAX_BODY_LEN};

const SURFACE: u32 = 0x151518;
const BORDER: u32 = 0x2a2a32;
const TEXT: u32 = 0xe8e8ec;
const MUTED: u32 = 0x8b8b95;
const ACCENT: u32 = 0x7aa2ff;
const ERROR_SURFACE: u32 = 0x201216;
const ERROR_BORDER: u32 = 0x5a2228;
const ERROR_TEXT: u32 = 0xff9aa2;
const WARNING_TEXT: u32 = 0xffc857;
const SUCCESS_TEXT: u32 = 0x6fd6a2;
const FONT: &str = "Segoe UI";

/// Longest copyable diagnostics string produced by [`ErrorDialogState::copy_text`].
pub const MAX_COPY_CHARS: usize = 1024;
/// Longest title accepted by [`ErrorDialogState::set_notice`].
pub const MAX_NOTICE_TITLE_CHARS: usize = 96;

/// Host effects. One activation emits exactly one event; no effect is applied here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorDialogEvent {
    /// Host applies an action without a dedicated event (install, check network,
    /// choose another file).
    Action(RecoveryAction),
    /// Host switches to the other engine.
    SwitchEngine,
    /// Host retries the current item.
    Retry,
    /// Host opens the settings view.
    OpenSettings,
    /// Host copies [`ErrorDialogState::copy_text`] to the clipboard.
    CopyDiagnostics,
    /// User closed the dialog; host removes it.
    Dismiss,
}

/// Non-error notices share the dialog chrome but use calmer colors and no actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Success,
    Info,
}

impl NoticeKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Info => "info",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Content {
    Issue(PlaybackIssue),
    Notice {
        kind: NoticeKind,
        title: String,
        body: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Control {
    Action(RecoveryAction),
    Detail,
    Fallback,
    Close,
}

/// UI-free dialog state: content, disclosure, ask-once gating, focus and events.
#[derive(Debug)]
pub struct ErrorDialogState {
    content: Content,
    detail_expanded: bool,
    fallback_checked: bool,
    fallback_asked: bool,
    focus: usize,
    dismissed: bool,
    events: Vec<ErrorDialogEvent>,
}

impl Default for ErrorDialogState {
    fn default() -> Self {
        let mut state = Self::new_notice(NoticeKind::Info, "", "");
        state.dismissed = true;
        state
    }
}

impl ErrorDialogState {
    pub fn new_issue(issue: PlaybackIssue) -> Self {
        let mut state = Self::default();
        state.set_issue(issue);
        state
    }

    pub fn new_notice(kind: NoticeKind, title: &str, body: &str) -> Self {
        Self {
            content: Content::Notice {
                kind,
                title: bounded(title, MAX_NOTICE_TITLE_CHARS),
                body: bounded(body, MAX_BODY_LEN),
            },
            detail_expanded: false,
            fallback_checked: false,
            fallback_asked: false,
            focus: 0,
            dismissed: false,
            events: Vec::new(),
        }
    }

    /// Feed a new error. The ask-once memory survives; disclosure and focus reset.
    pub fn set_issue(&mut self, issue: PlaybackIssue) {
        self.content = Content::Issue(issue);
        self.reset_focus();
    }

    pub fn set_notice(&mut self, kind: NoticeKind, title: &str, body: &str) {
        self.content = Content::Notice {
            kind,
            title: bounded(title, MAX_NOTICE_TITLE_CHARS),
            body: bounded(body, MAX_BODY_LEN),
        };
        self.reset_focus();
    }

    fn reset_focus(&mut self) {
        self.detail_expanded = false;
        self.fallback_checked = false;
        self.focus = 0;
        self.dismissed = false;
    }

    pub fn visible(&self) -> bool {
        !self.dismissed
    }

    pub fn issue(&self) -> Option<&PlaybackIssue> {
        match &self.content {
            Content::Issue(issue) => Some(issue),
            Content::Notice { .. } => None,
        }
    }

    pub fn title(&self) -> &str {
        match &self.content {
            Content::Issue(issue) => issue.title(),
            Content::Notice { title, .. } => title,
        }
    }

    pub fn body(&self) -> &str {
        match &self.content {
            Content::Issue(issue) => issue.body(),
            Content::Notice { body, .. } => body,
        }
    }

    pub fn severity(&self) -> Option<IssueSeverity> {
        self.issue().map(PlaybackIssue::severity)
    }

    fn severity_label(&self) -> &'static str {
        match &self.content {
            Content::Issue(issue) => issue.severity().label(),
            Content::Notice { kind, .. } => kind.label(),
        }
    }

    fn severity_color(&self) -> u32 {
        match &self.content {
            Content::Issue(issue) => match issue.severity() {
                IssueSeverity::Error => ERROR_TEXT,
                IssueSeverity::Warning => WARNING_TEXT,
            },
            Content::Notice { kind, .. } => match kind {
                NoticeKind::Success => SUCCESS_TEXT,
                NoticeKind::Info => ACCENT,
            },
        }
    }

    pub fn detail(&self) -> Option<&str> {
        self.issue()
            .filter(|issue| !issue.detail().is_empty())
            .map(PlaybackIssue::detail)
    }

    pub fn detail_expanded(&self) -> bool {
        self.detail_expanded
    }

    pub fn toggle_detail(&mut self) {
        self.detail_expanded = !self.detail_expanded;
    }

    /// Recovery steps offered for the current content, in display order.
    pub fn actions(&self) -> Vec<RecoveryAction> {
        match &self.content {
            Content::Issue(issue) => issue.actions().to_vec(),
            Content::Notice { .. } => Vec::new(),
        }
    }

    /// Enter activates this action when nothing else has been tabbed to.
    pub fn primary_action(&self) -> Option<RecoveryAction> {
        self.actions().into_iter().next()
    }

    /// The fallback checkbox only appears for engine-related issues and only
    /// until the host records that the one-time prompt has been used.
    pub fn fallback_option_visible(&self) -> bool {
        self.issue().is_some_and(PlaybackIssue::ask_once_fallback) && !self.fallback_asked
    }

    pub fn fallback_checked(&self) -> bool {
        self.fallback_checked
    }

    pub fn set_fallback_checked(&mut self, checked: bool) {
        if self.fallback_option_visible() {
            self.fallback_checked = checked;
        }
    }

    fn toggle_fallback(&mut self) {
        self.set_fallback_checked(!self.fallback_checked);
    }

    /// Host calls this after it has shown the one-time fallback prompt.
    /// `fallback_checked` is kept so the host can still read the request when
    /// it drains the SwitchEngine event.
    pub fn mark_fallback_asked(&mut self) {
        self.fallback_asked = true;
        self.focus = self.focus.min(self.controls().len() - 1);
    }

    pub fn focus_index(&self) -> usize {
        self.focus
    }

    fn controls(&self) -> Vec<Control> {
        let mut controls: Vec<Control> = self.actions().into_iter().map(Control::Action).collect();
        if self.detail().is_some() {
            controls.push(Control::Detail);
        }
        if self.fallback_option_visible() {
            controls.push(Control::Fallback);
        }
        controls.push(Control::Close);
        controls
    }

    fn focus_of(&self, control: Control) -> usize {
        self.controls()
            .iter()
            .position(|candidate| candidate == &control)
            .unwrap_or(usize::MAX)
    }

    /// Activate a recovery step: emit its event and close the dialog.
    pub fn activate(&mut self, action: RecoveryAction) {
        if !self.visible() || !self.actions().contains(&action) {
            return;
        }
        if action == RecoveryAction::SwitchEngine && self.fallback_checked {
            self.mark_fallback_asked();
        }
        self.events.push(event_for(&action));
        self.dismissed = true;
    }

    pub fn dismiss(&mut self) {
        if !self.visible() {
            return;
        }
        self.dismissed = true;
        self.events.push(ErrorDialogEvent::Dismiss);
    }

    /// Escape dismisses, Tab walks actions then disclosures then close, and
    /// Enter/Space activates the focused control (initially the primary action).
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        if !self.visible() {
            return false;
        }
        let controls = self.controls();
        match keystroke.key.as_str() {
            "tab" => {
                let step = if keystroke.modifiers.shift {
                    controls.len() - 1
                } else {
                    1
                };
                self.focus = (self.focus + step) % controls.len();
                true
            }
            "enter" | "return" | "space" => {
                let control = controls[self.focus.min(controls.len() - 1)].clone();
                match control {
                    Control::Action(action) => self.activate(action),
                    Control::Detail => self.toggle_detail(),
                    Control::Fallback => self.toggle_fallback(),
                    Control::Close => self.dismiss(),
                }
                true
            }
            "escape" | "esc" => {
                self.dismiss();
                true
            }
            _ => false,
        }
    }

    /// Redacted, bounded plain text for the host to copy. No clipboard access.
    pub fn copy_text(&self) -> String {
        let line = match &self.content {
            Content::Issue(issue) => issue.diagnostics(),
            Content::Notice { kind, title, body } => {
                format!("[{}] {}: {}", kind.label(), title, body)
            }
        };
        bounded(&redact_text(&line), MAX_COPY_CHARS)
    }

    /// Drain queued host effects in emission order.
    pub fn events(&mut self) -> Vec<ErrorDialogEvent> {
        std::mem::take(&mut self.events)
    }
}

/// Map a recovery step to the host effect it requests.
pub fn event_for(action: &RecoveryAction) -> ErrorDialogEvent {
    match action {
        RecoveryAction::SwitchEngine => ErrorDialogEvent::SwitchEngine,
        RecoveryAction::Retry => ErrorDialogEvent::Retry,
        RecoveryAction::OpenSettings => ErrorDialogEvent::OpenSettings,
        RecoveryAction::CopyDiagnostics => ErrorDialogEvent::CopyDiagnostics,
        other => ErrorDialogEvent::Action(other.clone()),
    }
}

/// Stable button label for a recovery step.
pub fn action_label(action: &RecoveryAction) -> String {
    match action {
        RecoveryAction::SwitchEngine => "Switch engine".to_owned(),
        RecoveryAction::ChooseAnotherFile => "Choose another file".to_owned(),
        RecoveryAction::OpenSettings => "Settings".to_owned(),
        RecoveryAction::InstallDependency(dependency) => {
            format!("Install {}", dependency.label())
        }
        RecoveryAction::Retry => "Retry".to_owned(),
        RecoveryAction::CheckNetwork => "Check network".to_owned(),
        RecoveryAction::CopyDiagnostics => "Copy diagnostics".to_owned(),
    }
}

/// Collapse control characters/whitespace and bound the character count.
fn bounded(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut count = 0;
    let mut last_space = false;
    for ch in text.chars() {
        if count == max {
            break;
        }
        let ch = if ch.is_control() { ' ' } else { ch };
        if ch.is_whitespace() {
            if !last_space && !out.is_empty() {
                out.push(' ');
                count += 1;
            }
            last_space = true;
        } else {
            out.push(ch);
            count += 1;
            last_space = false;
        }
    }
    out.trim().to_owned()
}

/// GPUI shell around [`ErrorDialogState`]. The host focuses the view, feeds
/// content with `set_issue` / `set_notice`, and drains `events` each frame.
pub struct ErrorDialogView {
    state: ErrorDialogState,
    focus: FocusHandle,
}

impl Focusable for ErrorDialogView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ErrorDialogView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            state: ErrorDialogState::default(),
            focus: cx.focus_handle(),
        }
    }

    pub fn focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub fn state(&self) -> &ErrorDialogState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut ErrorDialogState {
        &mut self.state
    }

    pub fn events(&mut self) -> Vec<ErrorDialogEvent> {
        self.state.events()
    }

    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        self.state.handle_key(keystroke)
    }

    pub fn set_issue(&mut self, issue: PlaybackIssue) {
        self.state.set_issue(issue);
    }

    pub fn set_notice(&mut self, kind: NoticeKind, title: &str, body: &str) {
        self.state.set_notice(kind, title, body);
    }

    pub fn dismiss(&mut self) {
        self.state.dismiss();
    }

    pub fn copy_text(&self) -> String {
        self.state.copy_text()
    }
}

impl Render for ErrorDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.state.visible() {
            return div().into_any_element();
        }
        let color = self.state.severity_color();
        let mut card = div()
            .id("error-dialog-card")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if this.handle_key(&event.keystroke) {
                    cx.notify();
                }
            }))
            .occlude()
            .w(px(520.0))
            .bg(if self.state.issue().is_some() {
                rgb(ERROR_SURFACE)
            } else {
                rgb(SURFACE)
            })
            .border_1()
            .border_color(if self.state.issue().is_some() {
                rgb(ERROR_BORDER)
            } else {
                rgb(BORDER)
            })
            .rounded_lg()
            .shadow_lg()
            .font_family(FONT)
            .text_color(rgb(TEXT))
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(18.0))
                    .pt(px(16.0))
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(color))
                            .child(self.state.title().to_owned()),
                    )
                    .child(
                        div()
                            .ml_auto()
                            .text_size(px(10.5))
                            .text_color(rgb(color))
                            .child(self.state.severity_label().to_owned()),
                    ),
            )
            .child(
                div()
                    .px(px(18.0))
                    .py(px(12.0))
                    .text_size(px(12.0))
                    .text_color(rgb(0xc6c6cd))
                    .child(self.state.body().to_owned()),
            );

        if let Some(detail) = self.state.detail() {
            card = card
                .child(self.detail_toggle(cx))
                .when(self.state.detail_expanded(), |this| {
                    this.child(
                        div()
                            .mx(px(18.0))
                            .mb(px(10.0))
                            .p(px(10.0))
                            .rounded_md()
                            .bg(rgb(0x101014))
                            .text_size(px(11.0))
                            .text_color(rgb(MUTED))
                            .child(detail.to_owned()),
                    )
                });
        }
        if self.state.fallback_option_visible() {
            card = card.child(self.fallback_toggle(cx));
        }

        let mut row = div()
            .flex()
            .flex_wrap()
            .justify_end()
            .gap(px(8.0))
            .px(px(18.0))
            .pb(px(16.0));
        for action in self.state.actions() {
            row = row.child(self.action_button(action, cx));
        }
        row = row.child(self.close_button(cx));
        div()
            .id("error-dialog-backdrop")
            .absolute()
            .inset_0()
            .bg(rgba(0x000000b4))
            .flex()
            .items_center()
            .justify_center()
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.dismiss();
                cx.notify();
            }))
            .child(card.child(row))
            .into_any_element()
    }
}

impl ErrorDialogView {
    fn button(
        &self,
        id: &'static str,
        label: String,
        focused: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self) + 'static,
    ) -> gpui::AnyElement {
        div()
            .id(ElementId::Name(id.into()))
            .h(px(30.0))
            .px(px(12.0))
            .rounded_md()
            .bg(if focused {
                rgb(0x232a3a)
            } else {
                rgb(0x24242b)
            })
            .border_1()
            .border_color(if focused { rgb(ACCENT) } else { rgb(BORDER) })
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(11.5))
            .text_color(rgb(0xc6c6cf))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(0x2d2d37)).text_color(rgb(0xffffff)))
            .child(label)
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                on_click(this);
                cx.notify();
            }))
            .into_any_element()
    }

    fn action_button(&self, action: RecoveryAction, cx: &mut Context<Self>) -> gpui::AnyElement {
        let focused =
            self.state.focus_index() == self.state.focus_of(Control::Action(action.clone()));
        self.button(
            "error-dialog-action",
            action_label(&action),
            focused,
            cx,
            move |this| this.state.activate(action.clone()),
        )
    }

    fn detail_toggle(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let label = if self.state.detail_expanded() {
            "Hide details"
        } else {
            "Show details"
        };
        let focused = self.state.focus_index() == self.state.focus_of(Control::Detail);
        self.button(
            "error-dialog-detail",
            label.to_owned(),
            focused,
            cx,
            |this| this.state.toggle_detail(),
        )
    }

    fn fallback_toggle(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let checked = self.state.fallback_checked();
        let focused = self.state.focus_index() == self.state.focus_of(Control::Fallback);
        div()
            .id("error-dialog-fallback")
            .mx(px(18.0))
            .mb(px(10.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .text_size(px(11.5))
            .text_color(rgb(0xc6c6cd))
            .cursor_pointer()
            .child(
                div()
                    .w(px(14.0))
                    .h(px(14.0))
                    .rounded_sm()
                    .border_1()
                    .border_color(if focused { rgb(ACCENT) } else { rgb(BORDER) })
                    .bg(if checked { rgb(ACCENT) } else { rgb(0x24242b) }),
            )
            .child("Ask once before switching engine")
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.state.toggle_fallback();
                cx.notify();
            }))
            .into_any_element()
    }

    fn close_button(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let focused = self.state.focus_index() == self.state.focus_of(Control::Close);
        self.button(
            "error-dialog-close",
            "Close".to_owned(),
            focused,
            cx,
            |this| this.state.dismiss(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback_errors::{classify, Dependency, PlaybackIssueKind};

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn issue(message: &str) -> ErrorDialogState {
        ErrorDialogState::new_issue(classify(message))
    }

    #[test]
    fn action_labels_cover_every_recovery_step() {
        let cases: &[(RecoveryAction, &str)] = &[
            (RecoveryAction::SwitchEngine, "Switch engine"),
            (RecoveryAction::ChooseAnotherFile, "Choose another file"),
            (RecoveryAction::OpenSettings, "Settings"),
            (
                RecoveryAction::InstallDependency(Dependency::Mpv),
                "Install mpv",
            ),
            (RecoveryAction::Retry, "Retry"),
            (RecoveryAction::CheckNetwork, "Check network"),
            (RecoveryAction::CopyDiagnostics, "Copy diagnostics"),
        ];
        for (action, label) in cases {
            assert_eq!(&action_label(action), label, "{action:?}");
        }
    }

    #[test]
    fn each_recovery_step_emits_its_host_event() {
        let steps = [
            RecoveryAction::SwitchEngine,
            RecoveryAction::ChooseAnotherFile,
            RecoveryAction::OpenSettings,
            RecoveryAction::InstallDependency(Dependency::Ffmpeg),
            RecoveryAction::Retry,
            RecoveryAction::CheckNetwork,
            RecoveryAction::CopyDiagnostics,
        ];
        let expected = [
            ErrorDialogEvent::SwitchEngine,
            ErrorDialogEvent::Action(RecoveryAction::ChooseAnotherFile),
            ErrorDialogEvent::OpenSettings,
            ErrorDialogEvent::Action(RecoveryAction::InstallDependency(Dependency::Ffmpeg)),
            ErrorDialogEvent::Retry,
            ErrorDialogEvent::Action(RecoveryAction::CheckNetwork),
            ErrorDialogEvent::CopyDiagnostics,
        ];
        for (step, event) in steps.iter().zip(expected) {
            assert_eq!(event_for(step), event, "{step:?}");
        }
    }

    #[test]
    fn buttons_and_mapping_match_the_issue_kind() {
        let cases: &[(&str, PlaybackIssueKind, &[RecoveryAction])] = &[
            (
                "mpv.exe was not found (install mpv)",
                PlaybackIssueKind::MpvMissing,
                &[
                    RecoveryAction::InstallDependency(Dependency::Mpv),
                    RecoveryAction::OpenSettings,
                    RecoveryAction::SwitchEngine,
                    RecoveryAction::CopyDiagnostics,
                ],
            ),
            (
                "connection timed out",
                PlaybackIssueKind::NetworkTimeout,
                &[
                    RecoveryAction::Retry,
                    RecoveryAction::CheckNetwork,
                    RecoveryAction::CopyDiagnostics,
                ],
            ),
            (
                "this stream has_drm=true and is protected content",
                PlaybackIssueKind::Drm,
                &[
                    RecoveryAction::ChooseAnotherFile,
                    RecoveryAction::CopyDiagnostics,
                ],
            ),
            (
                "something unexpected happened",
                PlaybackIssueKind::Unknown,
                &[
                    RecoveryAction::Retry,
                    RecoveryAction::OpenSettings,
                    RecoveryAction::CopyDiagnostics,
                ],
            ),
        ];
        for (message, kind, expected) in cases {
            let mut dialog = issue(message);
            assert_eq!(dialog.issue().unwrap().kind(), *kind, "{message}");
            assert_eq!(dialog.actions(), *expected, "{message}");
            assert_eq!(dialog.primary_action(), Some(expected[0].clone()));
            dialog.activate(RecoveryAction::SwitchEngine);
            assert_eq!(
                dialog.events(),
                if expected.contains(&RecoveryAction::SwitchEngine) {
                    vec![ErrorDialogEvent::SwitchEngine]
                } else {
                    Vec::new()
                },
                "{message}"
            );
        }
        let notice = ErrorDialogState::new_notice(NoticeKind::Info, "Saved", "Done");
        assert!(notice.actions().is_empty());
        assert!(notice.issue().is_none());
    }

    #[test]
    fn fallback_option_is_gated_and_asked_once() {
        let mut dialog = issue("mpv exited unexpectedly");
        assert!(dialog.fallback_option_visible());
        assert!(!dialog.fallback_checked());
        dialog.set_fallback_checked(true);
        assert!(dialog.fallback_checked());

        dialog.activate(RecoveryAction::SwitchEngine);
        assert_eq!(dialog.events(), vec![ErrorDialogEvent::SwitchEngine]);
        dialog.set_issue(classify("unsupported codec hevc"));
        assert!(!dialog.fallback_option_visible());
        assert!(!dialog.fallback_checked());
        dialog.set_fallback_checked(true);
        assert!(!dialog.fallback_checked());

        let mut network = issue("connection timed out");
        assert!(!network.fallback_option_visible());
        network.set_fallback_checked(true);
        assert!(!network.fallback_checked());
        network.activate(RecoveryAction::SwitchEngine);
        assert!(
            network.events().is_empty(),
            "unoffered action must be ignored"
        );
    }

    #[test]
    fn dismiss_is_emitted_once_and_a_new_issue_reopens() {
        let mut dialog = issue("connection timed out");
        dialog.dismiss();
        dialog.dismiss();
        assert_eq!(dialog.events(), vec![ErrorDialogEvent::Dismiss]);
        assert!(!dialog.visible());
        assert!(!dialog.handle_key(&key("tab")));
        assert!(dialog.events().is_empty());

        dialog.set_issue(classify("connection timed out"));
        assert!(dialog.visible());
        assert!(dialog.handle_key(&key("escape")));
        assert_eq!(dialog.events(), vec![ErrorDialogEvent::Dismiss]);
    }

    #[test]
    fn keyboard_walks_controls_and_enter_activates_the_primary_action() {
        let mut dialog = issue("connection timed out");
        assert_eq!(dialog.focus_index(), 0);
        assert!(dialog.handle_key(&key("enter")));
        assert_eq!(dialog.events(), vec![ErrorDialogEvent::Retry]);
        assert!(!dialog.visible());

        let mut dialog = issue("connection timed out");
        assert!(dialog.handle_key(&key("tab")));
        assert_eq!(dialog.focus_index(), 1);
        assert!(dialog.handle_key(&key("shift-tab")));
        assert_eq!(dialog.focus_index(), 0);
        assert!(dialog.handle_key(&key("space")));
        assert_eq!(dialog.events(), vec![ErrorDialogEvent::Retry]);
        assert!(!dialog.handle_key(&key("a")));
    }

    #[test]
    fn detail_disclosure_is_bounded_and_redacted_in_copy_text() {
        let mut dialog = issue(
            "GET https://alice:hunter2@media.test/private?token=abc failed; \
             magnet:?xt=urn:btih:SECRETVALUE; Authorization: Bearer BEARERSECRET",
        );
        assert!(dialog.detail().is_some());
        assert!(!dialog.detail_expanded());
        dialog.toggle_detail();
        assert!(dialog.detail_expanded());
        let detail = dialog.detail().unwrap().to_owned();
        assert!(detail.chars().count() <= crate::playback_errors::MAX_DETAIL_LEN);
        for secret in ["hunter2", "abc", "SECRETVALUE", "BEARERSECRET", "/private"] {
            assert!(!detail.contains(secret), "leaked {secret}: {detail}");
        }
        let copy = dialog.copy_text();
        for secret in ["hunter2", "abc", "SECRETVALUE", "BEARERSECRET"] {
            assert!(!copy.contains(secret), "leaked {secret}: {copy}");
        }
        assert!(copy.contains("[error]"));
        assert!(copy.chars().count() <= MAX_COPY_CHARS);
    }

    #[test]
    fn notices_are_bounded_non_error_and_redact_copy_text() {
        let mut dialog = ErrorDialogState::new_notice(
            NoticeKind::Success,
            &format!("{}Saved", "x".repeat(500)),
            &format!("https://alice:pw@example.test/private {}", "y".repeat(2000)),
        );
        assert!(dialog.visible());
        assert_eq!(dialog.severity(), None);
        assert!(dialog.detail().is_none());
        assert!(!dialog.fallback_option_visible());
        assert!(dialog.title().chars().count() <= MAX_NOTICE_TITLE_CHARS);
        assert!(dialog.body().chars().count() <= MAX_BODY_LEN);
        assert!(dialog.body().chars().all(|ch| !ch.is_control()));
        let copy = dialog.copy_text();
        assert!(copy.starts_with("[success]"), "{copy}");
        for secret in ["alice", "pw@", "private"] {
            assert!(!copy.contains(secret), "leaked {secret}: {copy}");
        }
        assert!(copy.chars().count() <= MAX_COPY_CHARS);
        assert_eq!(dialog.events(), Vec::new());
    }
}

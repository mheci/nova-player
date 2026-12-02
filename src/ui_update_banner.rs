//! Host-driven GPUI update banner.
//!
//! The view is presentation only: it renders the state and snapshot fed by the
//! host and reports user actions as [`UpdateBannerEvent`]s for the host to
//! apply to its [`crate::update_notification::UpdateNotifier`]. It never
//! checks for updates, downloads, installs, opens a browser or writes files.

use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    div, px, rgb, ClickEvent, Context, ElementId, FocusHandle, Focusable, FontWeight, Keystroke,
    Render, Window,
};

use crate::update_check::{UpdateError, UpdatePlan};
use crate::update_notification::{
    sanitize_release_notes, Action, PersistedUpdateState, UpdateState, DEFAULT_BANNER_DURATION,
    ERROR_BANNER_DURATION,
};

const SURFACE: u32 = 0x151518;
const BORDER: u32 = 0x2a2a32;
const TEXT: u32 = 0xe8e8ec;
const MUTED: u32 = 0x8b8b95;
const ACCENT: u32 = 0x7aa2ff;
const ERROR_SURFACE: u32 = 0x2a1316;
const ERROR_BORDER: u32 = 0x5a2228;
const ERROR_TEXT: u32 = 0xff9aa2;
const FONT: &str = "Segoe UI";

/// Maximum characters of the release-notes preview shown in the banner.
pub const NOTES_PREVIEW_CHARS: usize = 160;
/// Transient states (checking / up to date) leave the screen sooner.
pub const STATUS_BANNER_DURATION: Duration = Duration::from_secs(6);

/// Host-facing effects. Each action variant maps to one call on the host's
/// `UpdateNotifier`; nothing here performs I/O or starts a download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateBannerEvent {
    /// Host: `notifier.check_now(timestamp)`.
    CheckNow,
    /// Host: `notifier.remind_later(timestamp, Duration::ZERO)`.
    RemindLater,
    /// Host: `notifier.dismiss_version(timestamp)`.
    IgnoreVersion,
    /// Host: `notifier.open_release_page(timestamp)` and open the validated URL.
    OpenReleasePage,
    /// User dismissed the banner; host removes the view / current banner.
    Hidden,
    /// Auto-dismiss timer elapsed; host calls `notifier.tick(timestamp)`.
    AutoDismissed,
}

/// Identity of the currently displayed notification. A repeated feed of the
/// same phase must not restart the auto-dismiss timer.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    Checking(u64),
    Downloading(u64),
    Available(String),
    Ready(String),
    UpToDate,
    Error(UpdateError),
}

fn phase_of(state: &UpdateState) -> Option<Phase> {
    match state {
        UpdateState::Idle => None,
        UpdateState::Checking { token } => Some(Phase::Checking(*token)),
        UpdateState::DownloadingMetadata { token, .. } => Some(Phase::Downloading(*token)),
        UpdateState::Downloading { .. } => Some(Phase::Downloading(0)),
        UpdateState::Available { plan } => Some(Phase::Available(plan.latest.canonical())),
        UpdateState::ReadyToInstall { plan } => Some(Phase::Ready(plan.latest.canonical())),
        UpdateState::UpToDate => Some(Phase::UpToDate),
        UpdateState::Error { error } => Some(Phase::Error(*error)),
    }
}

fn duration_of(state: &UpdateState) -> Duration {
    match state {
        UpdateState::Error { .. } => ERROR_BANNER_DURATION,
        UpdateState::Idle | UpdateState::Checking { .. } | UpdateState::UpToDate => {
            STATUS_BANNER_DURATION
        }
        _ => DEFAULT_BANNER_DURATION,
    }
}

/// Actions exposed for each notifier state. There is deliberately no
/// install/download action; the close button is rendered separately.
fn actions_for(state: &UpdateState) -> &'static [Action] {
    match state {
        UpdateState::Idle | UpdateState::Checking { .. } => &[],
        UpdateState::DownloadingMetadata { .. }
        | UpdateState::Downloading { .. }
        | UpdateState::ReadyToInstall { .. } => &[Action::OpenReleasePage, Action::DismissVersion],
        UpdateState::Available { .. } => &[
            Action::OpenReleasePage,
            Action::RemindLater,
            Action::DismissVersion,
            Action::CheckNow,
        ],
        UpdateState::UpToDate | UpdateState::Error { .. } => &[Action::CheckNow],
    }
}

/// UI-free banner state: clock, timer, focus and outgoing events. The GPUI
/// view in this module only renders it and forwards input.
#[derive(Debug)]
pub struct UpdateBannerState {
    state: UpdateState,
    snapshot: PersistedUpdateState,
    notes: String,
    phase: Option<Phase>,
    dismissed: Option<Phase>,
    shown_at: Option<Instant>,
    focus: usize,
    events: Vec<UpdateBannerEvent>,
}

impl Default for UpdateBannerState {
    fn default() -> Self {
        Self::new()
    }
}

impl UpdateBannerState {
    pub fn new() -> Self {
        Self {
            state: UpdateState::Idle,
            snapshot: PersistedUpdateState::default(),
            notes: String::new(),
            phase: None,
            dismissed: None,
            shown_at: None,
            focus: 0,
            events: Vec::new(),
        }
    }

    /// Host feeds the notifier's current state. A new notification identity
    /// re-arms the auto-dismiss timer and un-hides the banner.
    pub fn set_state(&mut self, state: UpdateState, now: Instant) {
        let phase = phase_of(&state);
        if phase != self.phase {
            self.dismissed = None;
            self.shown_at = phase.as_ref().map(|_| now);
            self.focus = 0;
            self.phase = phase;
        }
        self.state = state;
    }

    /// Host feeds the notifier's persisted snapshot (ignore/snooze status).
    pub fn set_snapshot(&mut self, snapshot: PersistedUpdateState) {
        self.snapshot = snapshot;
    }

    /// Host feeds release notes. They are sanitized and preview-bounded here
    /// as plain text, so no markup or control characters can reach a label.
    pub fn set_release_notes(&mut self, notes: &str) {
        self.notes = preview(notes, NOTES_PREVIEW_CHARS);
    }

    /// Re-show the current notification (e.g. a version that was announced
    /// again after a snooze), re-arming its timer.
    pub fn show(&mut self, now: Instant) {
        if self.phase.is_some() {
            self.dismissed = None;
            self.shown_at = Some(now);
        }
    }

    /// Advance the host clock. Returns true when the banner auto-dismissed.
    pub fn tick(&mut self, now: Instant) -> bool {
        let (Some(phase), Some(shown_at)) = (self.phase.clone(), self.shown_at) else {
            return false;
        };
        if self.dismissed == self.phase
            || now.saturating_duration_since(shown_at) < duration_of(&self.state)
        {
            return false;
        }
        self.dismissed = Some(phase);
        self.shown_at = None;
        self.events.push(UpdateBannerEvent::AutoDismissed);
        true
    }

    /// Dismiss the banner now and report [`UpdateBannerEvent::Hidden`].
    pub fn hide(&mut self) {
        if !self.visible() {
            return;
        }
        self.dismissed = self.phase.clone();
        self.events.push(UpdateBannerEvent::Hidden);
    }

    pub fn visible(&self) -> bool {
        self.phase.is_some() && self.dismissed != self.phase
    }

    pub fn state(&self) -> &UpdateState {
        &self.state
    }

    fn plan(&self) -> Option<&UpdatePlan> {
        match &self.state {
            UpdateState::DownloadingMetadata { plan, .. }
            | UpdateState::Downloading { plan }
            | UpdateState::Available { plan }
            | UpdateState::ReadyToInstall { plan } => Some(plan),
            _ => None,
        }
    }

    pub fn snapshot(&self) -> &PersistedUpdateState {
        &self.snapshot
    }

    pub fn release_notes_preview(&self) -> &str {
        &self.notes
    }

    pub fn actions(&self) -> Vec<Action> {
        actions_for(&self.state).to_vec()
    }

    pub fn focus_index(&self) -> usize {
        self.focus
    }

    /// Drain queued host effects in emission order.
    pub fn events(&mut self) -> Vec<UpdateBannerEvent> {
        std::mem::take(&mut self.events)
    }

    /// Activate an action: queue the matching host event. Actions that move
    /// the notifier to a new state also hide the banner immediately.
    pub fn activate(&mut self, action: Action) {
        let event = match action {
            Action::CheckNow => UpdateBannerEvent::CheckNow,
            Action::RemindLater => UpdateBannerEvent::RemindLater,
            Action::DismissVersion => UpdateBannerEvent::IgnoreVersion,
            Action::OpenReleasePage => UpdateBannerEvent::OpenReleasePage,
            Action::CopyVersionInfo => return,
        };
        self.events.push(event);
        if matches!(
            action,
            Action::CheckNow | Action::RemindLater | Action::DismissVersion
        ) {
            self.dismissed = self.phase.clone();
        }
    }

    /// Tab / Shift-Tab walk the actions plus the close button; Enter or Space
    /// activates the focused control; Escape hides the banner.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        if !self.visible() {
            return false;
        }
        let count = self.actions().len() + 1;
        match keystroke.key.as_str() {
            "tab" => {
                let step = if keystroke.modifiers.shift {
                    count - 1
                } else {
                    1
                };
                self.focus = (self.focus + step) % count;
                true
            }
            "enter" | "return" | "space" => {
                let actions = self.actions();
                if self.focus == actions.len() {
                    self.hide();
                } else if let Some(action) = actions.get(self.focus).copied() {
                    self.activate(action);
                }
                true
            }
            "escape" | "esc" => {
                self.hide();
                true
            }
            _ => false,
        }
    }

    fn title(&self) -> &'static str {
        match &self.state {
            UpdateState::Idle => "",
            UpdateState::Checking { .. } => "Checking for updates",
            UpdateState::DownloadingMetadata { .. } => "Preparing update",
            UpdateState::Downloading { .. } => "Downloading update",
            UpdateState::Available { .. } => "Update available",
            UpdateState::ReadyToInstall { .. } => "Update ready to install",
            UpdateState::UpToDate => "Up to date",
            UpdateState::Error { .. } => "Update check failed",
        }
    }

    fn message(&self) -> String {
        let text = match &self.state {
            UpdateState::Idle => String::new(),
            UpdateState::Checking { .. } => "Looking for a newer release…".to_owned(),
            UpdateState::DownloadingMetadata { plan, .. } => {
                format!("Fetching release details for {}.", plan.latest)
            }
            UpdateState::Downloading { plan } => {
                format!("Downloading Nova Player {}.", plan.latest)
            }
            UpdateState::Available { plan } => format!(
                "Nova Player {} is available (current {}).",
                plan.latest, plan.current
            ),
            UpdateState::ReadyToInstall { plan } => {
                format!(
                    "Nova Player {} is prepared. Restart to apply it.",
                    plan.latest
                )
            }
            UpdateState::UpToDate => "You are running the latest version.".to_owned(),
            UpdateState::Error { error } => format!("{error}. Nova will try again later."),
        };
        preview(&text, 220)
    }

    fn version_chip(&self) -> Option<String> {
        let plan = self.plan()?;
        Some(preview(&format!("{} → {}", plan.current, plan.latest), 48))
    }

    fn hint(&self) -> Option<&'static str> {
        let version = self.plan()?.latest.canonical();
        if self
            .snapshot
            .ignored_versions
            .iter()
            .any(|v| v.trim().trim_start_matches(['v', 'V']) == version)
        {
            Some("Ignored for future checks")
        } else if self.snapshot.snoozed_version.as_deref() == Some(version.as_str())
            && self.snapshot.snooze_until_unix_secs.is_some()
        {
            Some("Reminder scheduled")
        } else {
            None
        }
    }
}

/// GPUI shell around [`UpdateBannerState`]. The host creates one view, focuses
/// it, feeds state/snapshot/notes and drains [`UpdateBannerView::events`].
pub struct UpdateBannerView {
    state: UpdateBannerState,
    focus: FocusHandle,
}

impl Focusable for UpdateBannerView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl UpdateBannerView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            state: UpdateBannerState::new(),
            focus: cx.focus_handle(),
        }
    }

    pub fn focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub fn state(&self) -> &UpdateBannerState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut UpdateBannerState {
        &mut self.state
    }

    pub fn events(&mut self) -> Vec<UpdateBannerEvent> {
        self.state.events()
    }

    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        self.state.handle_key(keystroke)
    }
}

impl Render for UpdateBannerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.state.visible() {
            return div().into_any_element();
        }
        let error = matches!(self.state.state(), UpdateState::Error { .. });
        let mut card = div()
            .id("update-banner")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if this.handle_key(&event.keystroke) {
                    cx.notify();
                }
            }))
            .w_full()
            .max_w(px(620.0))
            .px(px(14.0))
            .py(px(10.0))
            .rounded_md()
            .bg(if error {
                rgb(ERROR_SURFACE)
            } else {
                rgb(SURFACE)
            })
            .border_1()
            .border_color(if error {
                rgb(ERROR_BORDER)
            } else {
                rgb(BORDER)
            })
            .shadow_lg()
            .font_family(FONT)
            .text_color(rgb(TEXT))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().size(px(6.0)).rounded_full().bg(if error {
                        rgb(ERROR_TEXT)
                    } else {
                        rgb(ACCENT)
                    }))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if error { rgb(ERROR_TEXT) } else { rgb(TEXT) })
                            .child(self.state.title().to_owned()),
                    )
                    .when_some(self.state.version_chip(), |this, version| {
                        this.child(
                            div()
                                .text_size(px(10.5))
                                .text_color(rgb(MUTED))
                                .child(version),
                        )
                    })
                    .child(
                        div()
                            .ml_auto()
                            .text_size(px(10.5))
                            .text_color(rgb(MUTED))
                            .child("Esc"),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(if error {
                        rgb(ERROR_TEXT)
                    } else {
                        rgb(0xc8c8cf)
                    })
                    .child(self.state.message()),
            );
        if !self.state.release_notes_preview().is_empty() {
            card = card.child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(MUTED))
                    .child(self.state.release_notes_preview().to_owned()),
            );
        }
        if let Some(hint) = self.state.hint() {
            card = card.child(div().text_size(px(10.0)).text_color(rgb(MUTED)).child(hint));
        }
        let actions = self.state.actions();
        let mut row = div().flex().flex_wrap().items_center().gap(px(6.0));
        for (index, action) in actions.iter().enumerate() {
            row = row.child(self.action_button(*action, index, cx));
        }
        row = row.child(self.action_button_close(actions.len(), cx));
        card.child(row).into_any_element()
    }
}

impl UpdateBannerView {
    fn action_button(
        &self,
        action: Action,
        index: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        button(
            format!("update-banner-{action:?}"),
            action.label(),
            index == self.state.focus_index(),
            cx,
            move |this| this.state.activate(action),
        )
    }

    fn action_button_close(&self, index: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        button(
            "update-banner-close".to_owned(),
            "Close",
            index == self.state.focus_index(),
            cx,
            |this| this.state.hide(),
        )
    }
}

fn button(
    id: String,
    label: &'static str,
    focused: bool,
    cx: &mut Context<UpdateBannerView>,
    on_click: impl Fn(&mut UpdateBannerView) + 'static,
) -> gpui::AnyElement {
    div()
        .id(ElementId::Name(id.into()))
        .h(px(24.0))
        .px(px(9.0))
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
        .text_size(px(10.5))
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

/// Bounded plain-text preview. `sanitize_release_notes` strips markup,
/// control characters and oversized tags before the preview is cut.
fn preview(text: &str, max_chars: usize) -> String {
    let clean = sanitize_release_notes(text);
    let mut chars = clean.chars();
    let preview: String = chars.by_ref().take(max_chars.saturating_sub(1)).collect();
    if chars.next().is_some() && max_chars > 1 {
        format!("{preview}…")
    } else {
        preview
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update_check::{UpdatePlan, Version};

    fn base() -> Instant {
        Instant::now()
    }

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    fn plan(version: &str) -> UpdatePlan {
        UpdatePlan {
            current: Version::parse("0.2.0").unwrap(),
            latest: Version::parse(version).unwrap(),
            update_available: true,
            tag: format!("v{version}"),
            release_page: "https://github.com/mheci/nova-player/releases/tag/v0.3.0".into(),
            asset: None,
            checksums_url: None,
        }
    }

    fn available(version: &str) -> UpdateBannerState {
        let mut state = UpdateBannerState::new();
        state.set_state(
            UpdateState::Available {
                plan: plan(version),
            },
            base(),
        );
        state
    }

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    #[test]
    fn actions_emit_the_matching_host_events() {
        let mut state = available("0.3.0");
        state.activate(Action::OpenReleasePage);
        state.activate(Action::RemindLater);
        state.activate(Action::DismissVersion);
        state.activate(Action::CheckNow);
        assert_eq!(
            state.events(),
            vec![
                UpdateBannerEvent::OpenReleasePage,
                UpdateBannerEvent::RemindLater,
                UpdateBannerEvent::IgnoreVersion,
                UpdateBannerEvent::CheckNow,
            ]
        );
        // Copy version info is a notifier action but not part of this banner.
        state.activate(Action::CopyVersionInfo);
        assert!(state.events().is_empty());
    }

    #[test]
    fn notes_preview_is_plain_bounded_text() {
        let mut state = available("0.3.0");
        state.set_release_notes(&format!(
            "<script>alert(1)</script>\n# Release\u{1b} **bold** [link](https://evil.example)\u{0}\n{}",
            "a".repeat(NOTES_PREVIEW_CHARS * 3)
        ));
        let notes = state.release_notes_preview();
        assert!(notes.chars().count() <= NOTES_PREVIEW_CHARS);
        assert!(notes.ends_with('…'));
        assert!(notes.contains("alert(1)"));
        assert!(!notes.chars().any(char::is_control));
        assert!(!notes.contains(['<', '>', '*', '#', '[', ']', '`']));

        state.set_release_notes("Plain note");
        assert_eq!(state.release_notes_preview(), "Plain note");
    }

    #[test]
    fn action_visibility_follows_state() {
        let mut state = UpdateBannerState::new();
        state.set_state(UpdateState::Checking { token: 1 }, base());
        assert!(state.actions().is_empty());

        state.set_state(
            UpdateState::DownloadingMetadata {
                plan: plan("0.3.0"),
                token: 2,
            },
            base(),
        );
        assert_eq!(
            state.actions(),
            vec![Action::OpenReleasePage, Action::DismissVersion]
        );

        state.set_state(
            UpdateState::Available {
                plan: plan("0.3.0"),
            },
            base(),
        );
        assert_eq!(
            state.actions(),
            vec![
                Action::OpenReleasePage,
                Action::RemindLater,
                Action::DismissVersion,
                Action::CheckNow,
            ]
        );

        state.set_state(
            UpdateState::ReadyToInstall {
                plan: plan("0.3.0"),
            },
            base(),
        );
        assert_eq!(
            state.actions(),
            vec![Action::OpenReleasePage, Action::DismissVersion]
        );

        state.set_state(UpdateState::UpToDate, base());
        assert_eq!(state.actions(), vec![Action::CheckNow]);

        state.set_state(
            UpdateState::Error {
                error: UpdateError::Http,
            },
            base(),
        );
        assert_eq!(state.actions(), vec![Action::CheckNow]);
    }

    #[test]
    fn timer_uses_state_duration_and_does_not_restart_on_same_phase() {
        let t0 = base();
        let mut state = UpdateBannerState::new();
        state.set_state(
            UpdateState::Error {
                error: UpdateError::Http,
            },
            t0,
        );
        state.set_state(
            UpdateState::Error {
                error: UpdateError::Http,
            },
            at(t0, 15),
        );
        assert!(!state.tick(at(t0, 19)));
        assert!(state.tick(at(t0, 20)));
        assert!(!state.tick(at(t0, 30)));
        assert_eq!(state.events(), vec![UpdateBannerEvent::AutoDismissed]);
        assert!(!state.visible());

        let mut state = available("0.3.0");
        assert!(!state.tick(at(base(), 11)));
        assert!(state.tick(at(base(), 12)));

        let mut state = UpdateBannerState::new();
        state.set_state(UpdateState::UpToDate, base());
        assert!(!state.tick(at(base(), 5)));
        assert!(state.tick(at(base(), 6)));
    }

    #[test]
    fn hide_waits_for_a_new_phase_and_show_reshows() {
        let t0 = base();
        let mut state = available("0.3.0");
        state.hide();
        assert_eq!(state.events(), vec![UpdateBannerEvent::Hidden]);
        assert!(!state.visible());

        state.set_state(
            UpdateState::Available {
                plan: plan("0.3.0"),
            },
            at(t0, 1),
        );
        assert!(!state.visible(), "same phase stays hidden");

        state.set_state(UpdateState::UpToDate, at(t0, 2));
        assert!(state.visible());
        assert!(!state.tick(at(t0, 7)));
        assert!(state.tick(at(t0, 8)));

        state.show(at(t0, 9));
        assert!(state.visible());
        assert!(state.tick(at(t0, 15)));
    }

    #[test]
    fn keyboard_navigation_activates_and_hides() {
        let mut state = available("0.3.0");
        assert!(state.handle_key(&key("tab")));
        assert_eq!(state.focus_index(), 1);
        assert!(state.handle_key(&key("shift-tab")));
        assert_eq!(state.focus_index(), 0);
        assert!(state.handle_key(&key("enter")));
        assert_eq!(
            state.events(),
            vec![UpdateBannerEvent::OpenReleasePage],
            "Enter activates the focused action"
        );
        assert!(!state.handle_key(&key("f5")), "other keys bubble");

        let count = state.actions().len() + 1;
        for _ in 0..count {
            assert!(state.handle_key(&key("tab")));
        }
        assert_eq!(state.focus_index(), 0);
        assert!(state.handle_key(&key("escape")));
        assert!(!state.visible());
        assert!(
            !state.handle_key(&key("enter")),
            "hidden banner ignores keys"
        );
    }

    #[test]
    fn snapshot_marks_ignored_and_snoozed_versions() {
        let mut state = available("0.3.0");
        assert!(state.hint().is_none());
        state.set_snapshot(PersistedUpdateState {
            snoozed_version: Some("0.3.0".into()),
            snooze_until_unix_secs: Some(123),
            ..Default::default()
        });
        assert_eq!(state.hint(), Some("Reminder scheduled"));
        assert_eq!(state.snapshot().snoozed_version.as_deref(), Some("0.3.0"));

        state.set_snapshot(PersistedUpdateState {
            ignored_versions: vec!["v0.3.0".into()],
            ..Default::default()
        });
        assert_eq!(state.hint(), Some("Ignored for future checks"));
    }
}

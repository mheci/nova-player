//! Host-driven GPUI magnet/session panel.
//!
//! The view owns presentation, file-row navigation and queued [`MagnetEvent`]s.
//! The host owns the `magnet_ui::MagnetSession`, the torrent client, playback and
//! the clipboard: it feeds snapshots with `MagnetView::state_mut()` setters,
//! drains actions with `MagnetView::events()` and applies them to the session.
//! Nothing here parses a magnet, opens a socket, downloads or plays anything.

use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    div, px, relative, rgb, App, ClickEvent, Context, ElementId, FocusHandle, Focusable,
    FontWeight, KeyDownEvent, Keystroke, Render, Window,
};

use crate::library_ui::KeyStep;
use crate::magnet_ui::{self, PlayRequest, TorrentFile, TorrentProgress, FALLBACK_NAME};
use crate::playback_errors::PlaybackIssue;

use crate::palette::*;
const FONT: &str = "Geist";
const PAGE_SIZE: usize = 8;

/// Actions the host must perform. None is performed by the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MagnetEvent {
    Confirm(PlayRequest),
    ToggleFile(usize),
    Cancel,
    Retry,
    Close,
    CopyDiagnostics,
}

/// Display phase. The host derives this from its session; no magnet, info hash
/// or token is kept here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MagnetPhase {
    #[default]
    Idle,
    FetchingMetadata,
    SelectingFiles,
    Buffering,
    Playing,
    Error,
    Cancelled,
}

impl MagnetPhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "No active magnet",
            Self::FetchingMetadata => "Fetching metadata",
            Self::SelectingFiles => "Selecting files",
            Self::Buffering => "Buffering",
            Self::Playing => "Playing",
            Self::Error => "Error",
            Self::Cancelled => "Cancelled",
        }
    }

    fn can_select(self) -> bool {
        self == Self::SelectingFiles
    }

    fn can_cancel(self) -> bool {
        matches!(
            self,
            Self::FetchingMetadata | Self::SelectingFiles | Self::Buffering | Self::Playing
        )
    }

    fn can_retry(self) -> bool {
        matches!(self, Self::Error | Self::Cancelled)
    }
}

/// UI-free state behind [`MagnetView`], public for plain tests and hosts that
/// drive it without a GPUI window.
#[derive(Debug, Clone)]
pub struct MagnetPanelState {
    phase: MagnetPhase,
    display_name: String,
    files: Vec<TorrentFile>,
    selected: Vec<usize>,
    progress: TorrentProgress,
    issue: Option<PlaybackIssue>,
    cursor: usize,
    events: Vec<MagnetEvent>,
}

impl Default for MagnetPanelState {
    fn default() -> Self {
        Self {
            phase: MagnetPhase::Idle,
            display_name: FALLBACK_NAME.to_owned(),
            files: Vec::new(),
            selected: Vec::new(),
            progress: TorrentProgress::default(),
            issue: None,
            cursor: 0,
            events: Vec::new(),
        }
    }
}

impl MagnetPanelState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn phase(&self) -> MagnetPhase {
        self.phase
    }

    /// Sanitized title safe for any label.
    pub fn display_name(&self) -> &str {
        &self.display_name
    }

    pub fn files(&self) -> &[TorrentFile] {
        &self.files
    }

    pub fn selected(&self) -> &[usize] {
        &self.selected
    }

    pub fn progress(&self) -> &TorrentProgress {
        &self.progress
    }

    pub fn issue(&self) -> Option<&PlaybackIssue> {
        self.issue.as_ref()
    }

    /// Row under the keyboard cursor, or `None` when no files are shown.
    pub fn cursor(&self) -> Option<usize> {
        (!self.files.is_empty()).then_some(self.cursor)
    }

    /// Drain queued host actions in emission order.
    pub fn events(&mut self) -> Vec<MagnetEvent> {
        std::mem::take(&mut self.events)
    }

    /// `"42.5% · 3 peers · 1.2 MiB/s · ETA 00:12"`.
    pub fn progress_text(&self) -> String {
        format!(
            "{} · {} peers · {} · ETA {}",
            format_percent(self.progress.percent),
            self.progress.peers,
            format_speed(self.progress.bytes_per_sec),
            format_eta(self.progress.eta)
        )
    }

    /// Selected bytes versus all resolved bytes.
    pub fn size_text(&self) -> String {
        let selected = self
            .selected
            .iter()
            .filter_map(|index| self.files.iter().find(|file| file.index == *index))
            .fold(0u64, |total, file| total.saturating_add(file.size));
        let total = self
            .files
            .iter()
            .fold(0u64, |total, file| total.saturating_add(file.size));
        format!(
            "{} / {} selected",
            format_size(selected),
            format_size(total)
        )
    }

    /// Bounded, redacted line the host can put on the clipboard.
    pub fn diagnostics_text(&self) -> String {
        let issue = self
            .issue
            .as_ref()
            .map(PlaybackIssue::diagnostics)
            .unwrap_or_else(|| "no error".to_owned());
        format!(
            "[{}] {} · {} · {} · {}",
            self.phase.label(),
            self.display_name,
            self.progress_text(),
            self.size_text(),
            issue
        )
    }

    pub fn set_phase(&mut self, phase: MagnetPhase) {
        self.phase = phase;
        self.clamp_cursor();
    }

    /// Host supplies a resolved title (or `dn`); the panel sanitizes it again.
    pub fn set_display_name(&mut self, name: &str) {
        self.display_name = magnet_ui::sanitize_label(name, FALLBACK_NAME);
    }

    /// Host supplies resolved files and the session's selected indices.
    pub fn set_files(&mut self, files: Vec<TorrentFile>, selected: Vec<usize>) {
        let mut files = files;
        for file in &mut files {
            file.name = magnet_ui::sanitize_label(&file.name, &format!("file {}", file.index));
        }
        files.sort_by_key(|file| file.index);
        let mut selected = selected;
        selected.retain(|index| {
            files
                .iter()
                .any(|file| file.index == *index && file.playable)
        });
        selected.sort_unstable();
        selected.dedup();
        self.selected = selected;
        self.files = files;
        self.clamp_cursor();
    }

    pub fn set_progress(&mut self, progress: TorrentProgress) {
        self.progress = progress;
        self.progress.percent = if progress.percent.is_finite() {
            progress.percent.clamp(0.0, 100.0)
        } else {
            0.0
        };
    }

    pub fn set_issue(&mut self, issue: Option<PlaybackIssue>) {
        self.issue = issue;
    }

    /// Toggle one playable file during selection and queue [`MagnetEvent::ToggleFile`].
    pub fn toggle_file(&mut self, index: usize) -> bool {
        if !self.phase.can_select() {
            return false;
        }
        let Some(file) = self.files.iter().find(|file| file.index == index) else {
            return false;
        };
        if !file.playable {
            return false;
        }
        if let Some(position) = self.selected.iter().position(|selected| *selected == index) {
            self.selected.remove(position);
        } else {
            self.selected.push(index);
            self.selected.sort_unstable();
        }
        self.events.push(MagnetEvent::ToggleFile(index));
        true
    }

    /// Space/Enter: toggle the focused file row.
    pub fn toggle_cursor(&mut self) -> bool {
        let index = self.files.get(self.cursor).map(|file| file.index);
        index.is_some_and(|index| self.toggle_file(index))
    }

    /// Queue [`MagnetEvent::Confirm`] with the current selection and title.
    pub fn confirm(&mut self) -> bool {
        if !self.phase.can_select() || self.selected.is_empty() {
            return false;
        }
        self.events.push(MagnetEvent::Confirm(PlayRequest {
            file_indices: self.selected.clone(),
            title: self.display_name.clone(),
        }));
        true
    }

    pub fn cancel(&mut self) -> bool {
        if !self.phase.can_cancel() {
            return false;
        }
        self.events.push(MagnetEvent::Cancel);
        true
    }

    pub fn retry(&mut self) -> bool {
        if !self.phase.can_retry() {
            return false;
        }
        self.events.push(MagnetEvent::Retry);
        true
    }

    pub fn close(&mut self) -> bool {
        self.events.push(MagnetEvent::Close);
        true
    }

    pub fn copy_diagnostics(&mut self) -> bool {
        self.events.push(MagnetEvent::CopyDiagnostics);
        true
    }

    /// Consume a keystroke when the panel owns it. Only local cursor and
    /// selection state changes here; every host action goes through `events()`.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        let key = keystroke.key.as_str();
        let ctrl = keystroke.modifiers.control;
        let step = match key {
            "up" => Some(KeyStep::Up),
            "down" => Some(KeyStep::Down),
            "home" => Some(KeyStep::Home),
            "end" => Some(KeyStep::End),
            "pageup" => Some(KeyStep::PageUp),
            "pagedown" => Some(KeyStep::PageDown),
            _ => None,
        };
        if let Some(step) = step {
            return self.move_cursor(step);
        }
        match key {
            "enter" | "return" if ctrl => self.confirm(),
            "space" | "enter" | "return" => self.toggle_cursor(),
            "escape" | "esc" => self.close(),
            "r" => self.retry(),
            "delete" => self.cancel(),
            "c" => self.copy_diagnostics(),
            _ => false,
        }
    }

    pub fn move_cursor(&mut self, step: KeyStep) -> bool {
        if self.files.is_empty() {
            return false;
        }
        let last = self.files.len() - 1;
        let current = self.cursor;
        self.cursor = match step {
            KeyStep::Up => current.saturating_sub(1),
            KeyStep::Down => (current + 1).min(last),
            KeyStep::Home => 0,
            KeyStep::End => last,
            KeyStep::PageUp => current.saturating_sub(PAGE_SIZE),
            KeyStep::PageDown => (current + PAGE_SIZE).min(last),
        };
        true
    }

    fn clamp_cursor(&mut self) {
        self.cursor = self.cursor.min(self.files.len().saturating_sub(1));
    }
}

fn format_percent(value: f32) -> String {
    let value = if value.is_finite() {
        value.clamp(0.0, 100.0)
    } else {
        0.0
    };
    format!("{value:.1}%")
}

fn format_speed(bytes_per_sec: u64) -> String {
    if bytes_per_sec < 1024 {
        format!("{bytes_per_sec} B/s")
    } else if bytes_per_sec < 1024 * 1024 {
        format!("{:.1} KiB/s", bytes_per_sec as f64 / 1024.0)
    } else {
        format!("{:.1} MiB/s", bytes_per_sec as f64 / (1024.0 * 1024.0))
    }
}

fn format_eta(eta: Option<Duration>) -> String {
    match eta {
        None => "--:--".to_owned(),
        Some(duration) => {
            let seconds = duration.as_secs();
            let hours = seconds / 3600;
            let minutes = (seconds % 3600) / 60;
            let seconds = seconds % 60;
            if hours > 0 {
                format!("{hours}:{minutes:02}:{seconds:02}")
            } else {
                format!("{minutes:02}:{seconds:02}")
            }
        }
    }
}

fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

/// GPUI wrapper. The host creates it with `cx.new`, focuses it and drains
/// [`MagnetView::events`] to apply each action to its `MagnetSession`.
pub struct MagnetView {
    state: MagnetPanelState,
    focus: FocusHandle,
}

impl Focusable for MagnetView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl MagnetView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            state: MagnetPanelState::new(),
            focus: cx.focus_handle(),
        }
    }

    pub fn focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub fn state(&self) -> &MagnetPanelState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut MagnetPanelState {
        &mut self.state
    }

    pub fn events(&mut self) -> Vec<MagnetEvent> {
        self.state.events()
    }

    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        self.state.handle_key(keystroke)
    }
}

impl Render for MagnetView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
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
            .font_family(FONT)
            .text_color(rgb(TEXT))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if this.handle_key(&event.keystroke) {
                    cx.notify();
                }
            }))
            .child(self.header(cx))
            .child(self.summary())
            .child(self.files(cx))
            .child(self.error_panel())
            .child(self.footer(cx))
    }
}

impl MagnetView {
    fn header(&self, cx: &mut Context<Self>) -> gpui::Div {
        div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(14.0))
            .py(px(12.0))
            .border_b_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(self.state.display_name().to_owned()),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(TEXT_DIM))
                            .child("Magnet session"),
                    ),
            )
            .child(self.button(cx, "magnet-close", "Close", true, MagnetPanelState::close))
    }

    fn summary(&self) -> gpui::Div {
        let state = &self.state;
        let progress = state.progress();
        div()
            .px(px(14.0))
            .py(px(10.0))
            .flex()
            .flex_col()
            .gap(px(7.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(state.phase().label()),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(TEXT_DIM))
                            .child(state.size_text()),
                    ),
            )
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(5.0))
                    .rounded_full()
                    .bg(rgb(SURFACE_HOVER))
                    .child(
                        div()
                            .absolute()
                            .left(px(0.0))
                            .top(px(0.0))
                            .h(px(5.0))
                            .w(relative(if progress.percent.is_finite() {
                                (progress.percent / 100.0).clamp(0.0, 1.0)
                            } else {
                                0.0
                            }))
                            .rounded_full()
                            .bg(rgb(ACCENT)),
                    ),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(TEXT_DIM))
                    .child(state.progress_text()),
            )
    }

    fn files(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let mut body = div()
            .id("magnet-files")
            .mx(px(14.0))
            .mb(px(6.0))
            .max_h(relative(0.5))
            .overflow_y_scroll()
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_md()
            .flex()
            .flex_col();
        let selectable = self.state.phase().can_select();
        for (row, file) in self.state.files().iter().enumerate() {
            let index = file.index;
            let selected = self.state.selected().contains(&index);
            let focused = self.state.cursor() == Some(row);
            let playable = file.playable;
            body = body.child(
                div()
                    .id(ElementId::named_usize("magnet-file", row))
                    .h(px(28.0))
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(11.0))
                    .bg(if focused {
                        rgb(SURFACE_HOVER)
                    } else {
                        rgb(SURFACE)
                    })
                    .when(selectable && playable, |this| {
                        this.cursor_pointer()
                            .hover(|style| style.bg(rgb(SURFACE_HOVER)))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                if this.state.toggle_file(index) {
                                    cx.notify();
                                }
                            }))
                    })
                    .child(
                        div()
                            .w(px(12.0))
                            .text_color(if selected {
                                rgb(ACCENT_TEXT)
                            } else {
                                rgb(TEXT_DIM)
                            })
                            .child(if selected { "✓" } else { "·" }),
                    )
                    .child(div().flex_1().child(file.name.clone()))
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(if playable { rgb(TEXT_DIM) } else { rgb(MUTED) })
                            .child(if playable {
                                format_size(file.size)
                            } else {
                                "unsupported".to_owned()
                            }),
                    ),
            );
        }
        body
    }

    fn error_panel(&self) -> gpui::Div {
        let mut body = div()
            .mx(px(14.0))
            .mb(px(6.0))
            .px(px(10.0))
            .py(px(8.0))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_md()
            .flex()
            .flex_col()
            .gap(px(4.0));
        if let Some(issue) = self.state.issue() {
            body = body
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(DANGER))
                        .child(issue.title().to_owned()),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(rgb(TEXT_DIM))
                        .child(issue.body().to_owned()),
                );
        } else {
            body = body.child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(TEXT_DIM))
                    .child("↑↓ browse · Space/Enter toggle · Ctrl+Enter play · Esc close"),
            );
        }
        body
    }

    fn footer(&self, cx: &mut Context<Self>) -> gpui::Div {
        let state = &self.state;
        div()
            .px(px(14.0))
            .py(px(10.0))
            .border_t_1()
            .border_color(rgb(BORDER))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .gap(px(6.0))
                    .child(self.button(
                        cx,
                        "magnet-confirm",
                        "Play",
                        state.phase().can_select() && !state.selected().is_empty(),
                        MagnetPanelState::confirm,
                    ))
                    .child(self.button(
                        cx,
                        "magnet-cancel",
                        "Cancel",
                        state.phase().can_cancel(),
                        MagnetPanelState::cancel,
                    ))
                    .child(self.button(
                        cx,
                        "magnet-retry",
                        "Retry",
                        state.phase().can_retry(),
                        MagnetPanelState::retry,
                    )),
            )
            .child(self.button(
                cx,
                "magnet-copy",
                "Copy diagnostics",
                true,
                MagnetPanelState::copy_diagnostics,
            ))
    }

    fn button(
        &self,
        cx: &mut Context<Self>,
        id: &'static str,
        label: &'static str,
        enabled: bool,
        action: fn(&mut MagnetPanelState) -> bool,
    ) -> gpui::Stateful<gpui::Div> {
        let mut button = div()
            .id(id)
            .min_h(px(26.0))
            .px(px(9.0))
            .rounded_md()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(11.0))
            .bg(rgb(if enabled { BORDER } else { SURFACE_ALT }))
            .text_color(if enabled { rgb(TEXT) } else { rgb(TEXT_DIM) });
        if enabled {
            button = button
                .cursor_pointer()
                .hover(|style| style.bg(rgb(SURFACE_HOVER)));
        }
        button
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if action(&mut this.state) {
                    cx.notify();
                }
            }))
            .child(label)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::magnet_ui::MagnetError;
    use crate::playback_errors::PlaybackIssueKind;

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn file(index: usize, name: &str, size: u64, playable: bool) -> TorrentFile {
        TorrentFile {
            index,
            name: name.to_owned(),
            size,
            playable,
        }
    }

    fn selecting() -> MagnetPanelState {
        let mut state = MagnetPanelState::new();
        state.set_display_name("Summer Movie 1080p");
        state.set_files(
            vec![
                file(0, "readme.txt", 9_999_999, false),
                file(1, "sample.mkv", 500, true),
                file(2, "feature.mp4", 900, true),
            ],
            vec![2],
        );
        state.set_phase(MagnetPhase::SelectingFiles);
        state
    }

    #[test]
    fn confirm_toggle_cancel_retry_close_and_copy_emit_events() {
        let mut state = selecting();
        assert!(state.confirm());
        assert!(state.toggle_file(1));
        assert!(state.cancel());
        assert_eq!(
            state.events(),
            vec![
                MagnetEvent::Confirm(PlayRequest {
                    file_indices: vec![2],
                    title: "Summer Movie 1080p".to_owned(),
                }),
                MagnetEvent::ToggleFile(1),
                MagnetEvent::Cancel,
            ]
        );
        assert!(state.events().is_empty(), "events drain once");

        state.set_phase(MagnetPhase::Error);
        assert!(state.retry());
        assert!(state.close());
        assert!(state.copy_diagnostics());
        assert_eq!(
            state.events(),
            vec![
                MagnetEvent::Retry,
                MagnetEvent::Close,
                MagnetEvent::CopyDiagnostics,
            ]
        );
    }

    #[test]
    fn progress_formatting_clamps_and_formats_units() {
        assert_eq!(format_percent(f32::NAN), "0.0%");
        assert_eq!(format_percent(-4.0), "0.0%");
        assert_eq!(format_percent(500.0), "100.0%");
        assert_eq!(format_percent(42.56), "42.6%");
        assert_eq!(format_speed(0), "0 B/s");
        assert_eq!(format_speed(1024), "1.0 KiB/s");
        assert_eq!(format_speed(2 * 1024 * 1024), "2.0 MiB/s");
        assert_eq!(format_eta(None), "--:--");
        assert_eq!(format_eta(Some(Duration::from_secs(75))), "01:15");
        assert_eq!(format_eta(Some(Duration::from_secs(3661))), "1:01:01");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(3 * 1024 * 1024), "3.0 MiB");

        let mut state = selecting();
        state.set_progress(TorrentProgress {
            peers: 3,
            bytes_per_sec: 1024 * 1024,
            percent: 500.0,
            eta: Some(Duration::from_secs(30)),
        });
        assert_eq!(
            state.progress_text(),
            "100.0% · 3 peers · 1.0 MiB/s · ETA 00:30"
        );
        assert_eq!(
            state.size_text(),
            "900 B / 9.5 MiB selected",
            "only playable selected sizes count"
        );
    }

    #[test]
    fn selection_toggles_require_playable_files_and_selection_phase() {
        let mut state = selecting();
        assert!(!state.toggle_file(0), "text files cannot be selected");
        assert!(!state.toggle_file(99), "unknown index");
        assert!(state.toggle_file(2));
        assert!(state.selected().is_empty());
        assert!(!state.confirm(), "empty selection cannot play");
        assert!(!state.toggle_cursor(), "cursor starts on an unplayable row");
        assert!(state.move_cursor(KeyStep::Down));
        assert!(state.toggle_cursor());
        assert_eq!(state.selected(), &[1]);

        state.set_phase(MagnetPhase::Playing);
        assert!(!state.toggle_file(2), "toggles are selection-only");
        assert!(!state.confirm());
        assert_eq!(
            state.events(),
            vec![MagnetEvent::ToggleFile(2), MagnetEvent::ToggleFile(1)]
        );
    }

    #[test]
    fn error_and_retry_states_are_host_driven() {
        let mut state = selecting();
        assert!(!state.retry(), "retry only after error or cancel");
        state.set_phase(MagnetPhase::Buffering);
        assert!(state.cancel());
        assert!(!state.retry());
        state.set_phase(MagnetPhase::Error);
        assert!(!state.cancel());
        state.set_issue(Some(MagnetError::NoPeers.issue()));
        assert_eq!(
            state.issue().unwrap().kind(),
            PlaybackIssueKind::MagnetUnavailable
        );
        assert!(state.retry());
        assert_eq!(
            state.events(),
            vec![MagnetEvent::Cancel, MagnetEvent::Retry]
        );

        state.set_phase(MagnetPhase::Cancelled);
        state.set_issue(None);
        assert!(state.issue().is_none());
        assert!(state.retry());
    }

    #[test]
    fn keyboard_navigation_and_toggles() {
        let mut state = selecting();
        assert!(state.handle_key(&key("down")));
        assert_eq!(state.cursor(), Some(1));
        assert!(state.handle_key(&key("space")));
        assert_eq!(state.selected(), &[1, 2]);
        assert!(state.handle_key(&key("enter")));
        assert_eq!(state.selected(), &[2]);
        assert!(state.handle_key(&key("ctrl-enter")));
        assert_eq!(
            state.events(),
            vec![
                MagnetEvent::ToggleFile(1),
                MagnetEvent::ToggleFile(1),
                MagnetEvent::Confirm(PlayRequest {
                    file_indices: vec![2],
                    title: "Summer Movie 1080p".to_owned(),
                }),
            ]
        );
        assert!(state.handle_key(&key("end")));
        assert_eq!(state.cursor(), Some(2));
        assert!(state.handle_key(&key("home")));
        assert_eq!(state.cursor(), Some(0));
        assert!(state.handle_key(&key("escape")));
        assert!(state.handle_key(&key("c")));
        assert_eq!(
            state.events(),
            vec![MagnetEvent::Close, MagnetEvent::CopyDiagnostics]
        );
        assert!(!state.handle_key(&key("q")), "unknown keys bubble");
    }

    #[test]
    fn empty_and_unknown_metadata_stay_safe() {
        let mut state = MagnetPanelState::new();
        assert_eq!(state.display_name(), FALLBACK_NAME);
        assert!(state.files().is_empty());
        assert!(state.cursor().is_none());
        assert_eq!(state.size_text(), "0 B / 0 B selected");
        assert!(state.progress_text().contains("0.0%"));
        assert!(state.progress_text().contains("ETA --:--"));
        assert!(state.diagnostics_text().contains(FALLBACK_NAME));
        assert!(state.diagnostics_text().contains("no error"));
        assert!(!state.toggle_cursor());
        assert!(!state.handle_key(&key("down")));
        assert!(!state.confirm());
        assert!(!state.cancel());
        assert!(!state.retry());

        const SECRET: &str = "https://user:pass@example.test/announce?passkey=SECRETKEY";
        state.set_display_name(SECRET);
        assert_eq!(state.display_name(), FALLBACK_NAME);
        state.set_files(
            vec![file(0, "\u{202e}secret=SECRETKEY&movie.mkv", 10, true)],
            vec![0],
        );
        assert!(!state.files()[0].name.contains("SECRETKEY"));
        assert!(!state.files()[0].name.contains('\u{202e}'));
        assert_eq!(state.selected(), &[0], "safe name stays selectable");
        state.set_progress(TorrentProgress {
            percent: f32::INFINITY,
            ..TorrentProgress::default()
        });
        assert!(state.progress_text().starts_with("0.0%"));
        assert!(!format!("{state:?}").contains("SECRETKEY"));
    }
}

//! Host-driven GPUI subtitle timing panel.
//!
//! The view owns presentation, cue navigation and the timing draft in a
//! [`SubtitleSync`]. The host feeds cues and the current playback time, and
//! drains [`SubtitleSyncEvent`] values with [`SubtitleSyncView::events`]. Only
//! the host exports or applies cues; this view never touches the filesystem.

use gpui::prelude::*;
use gpui::{
    div, px, relative, rgb, App, ClickEvent, Context, ElementId, FontWeight, Keystroke, Render,
    Window,
};

use crate::subs::Cue;
use crate::subtitle_search::SubtitleFormat;
use crate::subtitle_sync::{
    DiffSummary, ScaleAnchor, SubtitleSync, TimeField, TimingWarning, WarningKind,
};
use crate::text_edit::{self, KeyEdit, TextEditState};

use crate::palette::*;
const FONT: &str = "Geist";
const PAGE_SIZE: usize = 12;
const MAX_VISIBLE_WARNINGS: usize = 3;
const SHIFT_STEPS: [i64; 6] = [-500, -100, -50, 50, 100, 500];

/// Actions the host must carry out. Editing stays in the local draft; only
/// export, apply and close need host-side effects.
#[derive(Debug, Clone, PartialEq)]
pub enum SubtitleSyncEvent {
    Shift(i64),
    Scale(f64),
    EditCue {
        index: usize,
        start_ms: i64,
        end_ms: i64,
    },
    Undo,
    Redo,
    Reset,
    Export(SubtitleFormat),
    Apply,
    Close,
}

enum EditTarget {
    Cue {
        index: usize,
        field: TimeField,
        draft: TextEditState,
    },
    Scale,
}

/// GPUI shell around [`SubtitleSync`]. All host feeds are snapshots; no event
/// mutates playback, settings or files by itself.
pub struct SubtitleSyncView {
    editor: SubtitleSync,
    events: Vec<SubtitleSyncEvent>,
    cursor: usize,
    current_ms: i64,
    editing: Option<EditTarget>,
    scale_field: TextEditState,
    scale_focused: bool,
    error: Option<String>,
}

impl Default for SubtitleSyncView {
    fn default() -> Self {
        Self::new()
    }
}

impl SubtitleSyncView {
    pub fn new() -> Self {
        Self {
            editor: SubtitleSync::new(&[]).expect("empty cue list is valid"),
            events: Vec::new(),
            cursor: 0,
            current_ms: 0,
            editing: None,
            scale_field: TextEditState::with_limits("Scale factor", 16, 16),
            scale_focused: false,
            error: None,
        }
    }

    // ---- host feeds ----------------------------------------------------------

    /// Replace the cue snapshot and discard the old draft/history. Invalid
    /// snapshots are rejected and the previous cues stay in place.
    pub fn set_cues(&mut self, cues: &[Cue]) -> bool {
        match SubtitleSync::new(cues) {
            Ok(editor) => {
                self.editor = editor;
                self.cursor = 0;
                self.editing = None;
                self.error = None;
                true
            }
            Err(err) => {
                self.error = Some(err.to_string());
                false
            }
        }
    }

    /// Playback position in seconds; drives the current-cue highlight.
    pub fn set_current_time(&mut self, seconds: f64) {
        self.current_ms = if seconds.is_finite() && seconds > 0.0 {
            (seconds * 1000.0).round() as i64
        } else {
            0
        };
    }

    // ---- read side -----------------------------------------------------------

    /// Drain queued host effects in emission order.
    pub fn events(&mut self) -> Vec<SubtitleSyncEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn editor(&self) -> &SubtitleSync {
        &self.editor
    }

    pub fn cues(&self) -> &[Cue] {
        self.editor.cues()
    }

    pub fn len(&self) -> usize {
        self.editor.len()
    }

    pub fn is_empty(&self) -> bool {
        self.editor.is_empty()
    }

    pub fn is_dirty(&self) -> bool {
        self.editor.is_dirty()
    }

    pub fn cursor(&self) -> Option<usize> {
        (!self.is_empty()).then_some(self.cursor)
    }

    pub fn current_ms(&self) -> i64 {
        self.current_ms
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn scale_factor(&self) -> Option<f64> {
        self.scale_field.text().trim().parse().ok()
    }

    pub fn scale_text(&self) -> &str {
        self.scale_field.text()
    }

    pub fn set_scale_text(&mut self, text: &str) {
        self.scale_field.set_text(text);
        self.error = None;
    }

    /// Cue active at the fed playback position, latest start winning on overlap.
    pub fn current_cue(&self) -> Option<usize> {
        self.editor.cues().iter().rposition(|cue| {
            let start = ms_of(cue.start);
            let end = ms_of(cue.end);
            start <= self.current_ms && self.current_ms < end
        })
    }

    pub fn diff(&self) -> DiffSummary {
        self.editor.diff()
    }

    pub fn warnings(&self) -> Vec<TimingWarning> {
        self.editor.warnings()
    }

    /// Human-readable warnings for the panel and for host diagnostics.
    pub fn warning_lines(&self) -> Vec<String> {
        self.editor
            .warnings()
            .iter()
            .take(MAX_VISIBLE_WARNINGS)
            .map(|warning| match warning.kind {
                WarningKind::Overlap => format!(
                    "Cue {} overlaps cue {}",
                    warning.first + 1,
                    warning.second + 1
                ),
                WarningKind::OutOfOrder => format!(
                    "Cue {} starts before cue {}",
                    warning.second + 1,
                    warning.first + 1
                ),
            })
            .collect()
    }

    /// Rendered text for the host to write or display after `Export(format)`.
    pub fn export_text(&self, format: SubtitleFormat) -> String {
        self.editor.export(format)
    }

    // ---- actions -------------------------------------------------------------

    fn push(&mut self, event: SubtitleSyncEvent) {
        self.events.push(event);
    }

    /// Apply a shift to the draft and report it. Out-of-range shifts are refused.
    pub fn shift(&mut self, delta_ms: i64) -> bool {
        match self.editor.shift(delta_ms) {
            Ok(()) => {
                self.error = None;
                self.push(SubtitleSyncEvent::Shift(delta_ms));
                true
            }
            Err(err) => {
                self.error = Some(err.to_string());
                false
            }
        }
    }

    /// Scale the draft around time zero and report it.
    pub fn scale(&mut self, factor: f64) -> bool {
        match self.editor.scale(factor, ScaleAnchor::Origin) {
            Ok(()) => {
                self.scale_field.set_text(&factor.to_string());
                self.scale_focused = false;
                self.error = None;
                self.push(SubtitleSyncEvent::Scale(factor));
                true
            }
            Err(err) => {
                self.error = Some(err.to_string());
                false
            }
        }
    }

    /// Replace one cue's times in the draft and report the requested values.
    pub fn edit_cue(&mut self, index: usize, start_ms: i64, end_ms: i64) -> bool {
        match self.editor.edit_cue(index, start_ms, end_ms) {
            Ok(()) => {
                self.cursor = index;
                self.error = None;
                self.push(SubtitleSyncEvent::EditCue {
                    index,
                    start_ms,
                    end_ms,
                });
                true
            }
            Err(err) => {
                self.error = Some(err.to_string());
                false
            }
        }
    }

    pub fn undo(&mut self) -> bool {
        if !self.editor.undo() {
            return false;
        }
        self.editing = None;
        self.error = None;
        self.push(SubtitleSyncEvent::Undo);
        true
    }

    pub fn redo(&mut self) -> bool {
        if !self.editor.redo() {
            return false;
        }
        self.editing = None;
        self.error = None;
        self.push(SubtitleSyncEvent::Redo);
        true
    }

    pub fn reset(&mut self) -> bool {
        if !self.editor.reset() {
            return false;
        }
        self.editing = None;
        self.error = None;
        self.push(SubtitleSyncEvent::Reset);
        true
    }

    pub fn export(&mut self, format: SubtitleFormat) {
        self.push(SubtitleSyncEvent::Export(format));
    }

    pub fn apply(&mut self) {
        self.push(SubtitleSyncEvent::Apply);
    }

    pub fn close(&mut self) {
        self.push(SubtitleSyncEvent::Close);
    }

    // ---- editing and navigation ----------------------------------------------

    pub fn begin_edit(&mut self, index: usize, field: TimeField) -> bool {
        let Some(cue) = self.editor.cues().get(index) else {
            return false;
        };
        let ms = match field {
            TimeField::Start => ms_of(cue.start),
            TimeField::End => ms_of(cue.end),
        };
        self.cursor = index;
        let mut draft = TextEditState::with_limits("Milliseconds", 16, 16);
        draft.set_text(&ms.to_string());
        self.editing = Some(EditTarget::Cue {
            index,
            field,
            draft,
        });
        self.error = None;
        true
    }

    pub fn begin_scale_edit(&mut self) {
        self.scale_focused = true;
        self.editing = Some(EditTarget::Scale);
        self.error = None;
    }

    pub fn cancel_edit(&mut self) {
        if matches!(self.editing, Some(EditTarget::Scale)) {
            let committed = self.scale_field.committed().to_owned();
            self.scale_field.set_text(&committed);
        }
        self.editing = None;
        self.scale_focused = false;
    }

    /// Commit the active draft; invalid drafts stay in the field with an error.
    pub fn commit_edit(&mut self) -> bool {
        match self.editing.take() {
            Some(EditTarget::Cue {
                index,
                field,
                draft,
            }) => {
                let Ok(value) = draft.text().trim().parse::<i64>() else {
                    self.editing = Some(EditTarget::Cue {
                        index,
                        field,
                        draft,
                    });
                    self.error = Some("Cue times must be whole milliseconds".into());
                    return false;
                };
                self.edit_cue_at(index, field, value)
            }
            Some(EditTarget::Scale) => {
                let Some(factor) = self.scale_factor() else {
                    self.editing = Some(EditTarget::Scale);
                    self.error = Some("Scale must be a number".into());
                    return false;
                };
                if !self.scale(factor) {
                    self.editing = Some(EditTarget::Scale);
                    return false;
                }
                true
            }
            None => false,
        }
    }

    fn edit_cue_at(&mut self, index: usize, field: TimeField, value: i64) -> bool {
        let Some(cue) = self.editor.cues().get(index) else {
            return false;
        };
        let start = ms_of(cue.start);
        let end = ms_of(cue.end);
        let (start, end) = match field {
            TimeField::Start => (value, end),
            TimeField::End => (start, value),
        };
        self.edit_cue(index, start, end)
    }

    fn select(&mut self, index: usize) -> bool {
        if self.is_empty() {
            return false;
        }
        self.cursor = index.min(self.editor.len() - 1);
        true
    }

    fn move_cursor(&mut self, step: isize) -> bool {
        if self.is_empty() {
            return false;
        }
        let last = self.editor.len() as isize - 1;
        self.cursor = (self.cursor as isize + step).clamp(0, last) as usize;
        true
    }

    /// `true` means the panel consumed the key; the host must not dispatch it.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        let key = keystroke.key.as_str();
        let ctrl = keystroke.modifiers.control
            && !keystroke.modifiers.alt
            && !keystroke.modifiers.platform;
        let shift = keystroke.modifiers.shift;

        if ctrl {
            match key {
                "z" => {
                    if shift {
                        self.redo();
                    } else {
                        self.undo();
                    }
                    return true;
                }
                "y" => return self.redo(),
                _ => {}
            }
        }

        if self.editing.is_some() {
            match key {
                "escape" | "esc" => {
                    self.cancel_edit();
                    return true;
                }
                "enter" | "return" | "tab" => return self.commit_edit(),
                "up" | "down" | "pageup" | "pagedown" => {
                    if !self.commit_edit() {
                        return true;
                    }
                }
                _ => {
                    let edit = text_edit::key_edit(&typed_key(keystroke), ctrl, shift);
                    if matches!(
                        edit,
                        KeyEdit::None | KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste
                    ) {
                        return false;
                    }
                    match self.editing.as_mut() {
                        Some(EditTarget::Cue { draft, .. }) => {
                            draft.apply(edit, "");
                        }
                        Some(EditTarget::Scale) => {
                            self.scale_field.apply(edit, "");
                        }
                        None => {}
                    }
                    self.error = None;
                    return true;
                }
            }
        }

        match key {
            "up" => self.move_cursor(-1),
            "down" => self.move_cursor(1),
            "pageup" => self.move_cursor(-(PAGE_SIZE as isize)),
            "pagedown" => self.move_cursor(PAGE_SIZE as isize),
            "home" => self.select(0),
            "end" => self.select(self.editor.len().saturating_sub(1)),
            "tab" => {
                self.begin_scale_edit();
                true
            }
            "enter" | "return" => self.begin_edit(self.cursor, TimeField::Start),
            "escape" | "esc" => {
                self.close();
                true
            }
            _ => false,
        }
    }
}

impl Render for SubtitleSyncView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let diff = self.diff().to_string();
        let warnings = self.warning_lines();
        let warning_last = warnings.len();
        let warning_note = if self.editor.diff().overlap_warnings > warnings.len() {
            " (and more)"
        } else {
            ""
        };
        let rows = (0..self.editor.len())
            .map(|index| self.cue_row(index, cx))
            .collect::<Vec<_>>();

        div()
            .occlude()
            .w(px(620.0))
            .max_w(relative(0.94))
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
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(16.0))
                    .py(px(12.0))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(15.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Subtitle timing"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(TEXT_DIM))
                                    .child(format!("{} cues", self.editor.len())),
                            ),
                    )
                    .child(button(
                        "sync-close".into(),
                        "\u{d7}".into(),
                        cx,
                        |this, _| this.close(),
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(16.0))
                    .py(px(8.0))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(TEXT_DIM))
                            .child("Shift"),
                    )
                    .children(SHIFT_STEPS.iter().map(|delta| {
                        button(
                            format!("sync-shift-{delta}"),
                            format!("{delta:+}"),
                            cx,
                            move |this, _| {
                                this.shift(*delta);
                            },
                        )
                    }))
                    .child(div().flex_1())
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(TEXT_DIM))
                            .child("Scale"),
                    )
                    .child(self.scale_field(cx))
                    .child(button(
                        "sync-scale-apply".into(),
                        "Apply".into(),
                        cx,
                        |this, _| {
                            if let Some(factor) = this.scale_factor() {
                                this.scale(factor);
                            } else {
                                this.error = Some("Scale must be a number".into());
                            }
                        },
                    )),
            )
            .when(!warnings.is_empty(), |this| {
                this.child(
                    div()
                        .px(px(16.0))
                        .py(px(6.0))
                        .bg(rgb(SURFACE_ALT))
                        .border_b_1()
                        .border_color(rgb(BORDER))
                        .text_size(px(10.5))
                        .text_color(rgb(DANGER))
                        .children(warnings.into_iter().enumerate().map(|(index, line)| {
                            div().child(format!(
                                "{line}{}",
                                if index + 1 == warning_last {
                                    warning_note
                                } else {
                                    ""
                                }
                            ))
                        })),
                )
            })
            .when(self.error.is_some(), |this| {
                this.child(
                    div()
                        .px(px(16.0))
                        .py(px(5.0))
                        .text_size(px(10.5))
                        .text_color(rgb(DANGER))
                        .child(self.error.clone().unwrap_or_default()),
                )
            })
            .child(
                div()
                    .id("sync-cue-list")
                    .flex_1()
                    .min_h(px(0.0))
                    .max_h(px(300.0))
                    .overflow_y_scroll()
                    .px(px(8.0))
                    .py(px(6.0))
                    .children(rows)
                    .when(self.is_empty(), |this| {
                        this.child(
                            div()
                                .h(px(72.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(12.0))
                                .text_color(rgb(TEXT_DIM))
                                .child("No subtitle cues loaded"),
                        )
                    }),
            )
            .child(
                div()
                    .px(px(16.0))
                    .py(px(8.0))
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .text_size(px(10.5))
                    .text_color(if self.is_dirty() {
                        rgb(ACCENT_TEXT)
                    } else {
                        rgb(TEXT_DIM)
                    })
                    .child(diff),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(16.0))
                    .pb(px(12.0))
                    .child(button("sync-undo".into(), "Undo".into(), cx, |this, _| {
                        this.undo();
                    }))
                    .child(button("sync-redo".into(), "Redo".into(), cx, |this, _| {
                        this.redo();
                    }))
                    .child(button(
                        "sync-reset".into(),
                        "Reset".into(),
                        cx,
                        |this, _| {
                            this.reset();
                        },
                    ))
                    .child(div().flex_1())
                    .child(button(
                        "sync-export-srt".into(),
                        "SRT".into(),
                        cx,
                        |this, _| this.export(SubtitleFormat::Srt),
                    ))
                    .child(button(
                        "sync-export-vtt".into(),
                        "VTT".into(),
                        cx,
                        |this, _| this.export(SubtitleFormat::Vtt),
                    ))
                    .child(button(
                        "sync-export-ass".into(),
                        "ASS".into(),
                        cx,
                        |this, _| this.export(SubtitleFormat::Ass),
                    ))
                    .child(button(
                        "sync-apply".into(),
                        "Apply".into(),
                        cx,
                        |this, _| this.apply(),
                    )),
            )
    }
}

impl SubtitleSyncView {
    fn cue_row(&self, index: usize, cx: &Context<Self>) -> gpui::AnyElement {
        let cue = &self.editor.cues()[index];
        let selected = index == self.cursor;
        let current = self.current_cue() == Some(index);
        let label = cue.text.lines().next().unwrap_or_default().to_owned();
        div()
            .id(ElementId::named_usize("sync-cue", index))
            .min_h(px(38.0))
            .mb(px(2.0))
            .px(px(8.0))
            .rounded_md()
            .flex()
            .items_center()
            .gap(px(8.0))
            .bg(if selected || current {
                rgb(SURFACE_HOVER)
            } else {
                rgb(SURFACE_ALT)
            })
            .border_l_2()
            .border_color(if current {
                rgb(ACCENT)
            } else {
                rgb(SURFACE_ALT)
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.select(index);
                cx.notify();
            }))
            .child(
                div()
                    .w(px(22.0))
                    .text_size(px(10.0))
                    .text_color(rgb(TEXT_DIM))
                    .child(format!("{}", index + 1)),
            )
            .child(self.time_cell(index, TimeField::Start, cx))
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(rgb(TEXT_DIM))
                    .child("→"),
            )
            .child(self.time_cell(index, TimeField::End, cx))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .text_size(px(11.5))
                    .text_color(rgb(TEXT))
                    .child(label),
            )
            .into_any_element()
    }

    fn time_cell(&self, index: usize, field: TimeField, cx: &Context<Self>) -> gpui::AnyElement {
        let editing = matches!(
            &self.editing,
            Some(EditTarget::Cue { index: i, field: f, .. }) if *i == index && *f == field
        );
        let text = if editing {
            match &self.editing {
                Some(EditTarget::Cue { draft, .. }) => draft.text().to_owned(),
                _ => String::new(),
            }
        } else {
            let cue = &self.editor.cues()[index];
            format_ms(match field {
                TimeField::Start => ms_of(cue.start),
                TimeField::End => ms_of(cue.end),
            })
        };
        div()
            .id(ElementId::Name(format!("sync-{field:?}-{index}").into()))
            .w(px(80.0))
            .h(px(24.0))
            .px(px(4.0))
            .rounded_sm()
            .bg(if editing {
                rgb(SURFACE_HOVER)
            } else {
                rgb(SURFACE)
            })
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(10.5))
            .child(text)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.begin_edit(index, field);
                cx.notify();
            }))
            .into_any_element()
    }

    fn scale_field(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let editing = matches!(self.editing, Some(EditTarget::Scale)) || self.scale_focused;
        div()
            .id("sync-scale-field")
            .w(px(56.0))
            .h(px(24.0))
            .px(px(6.0))
            .rounded_sm()
            .bg(if editing {
                rgb(SURFACE_HOVER)
            } else {
                rgb(SURFACE_ALT)
            })
            .border_1()
            .border_color(rgb(BORDER))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(11.0))
            .child(self.scale_field.text().to_owned())
            .on_click(cx.listener(|this, _, _, cx| {
                this.begin_scale_edit();
                cx.notify();
            }))
    }
}

fn button(
    id: String,
    label: String,
    cx: &Context<SubtitleSyncView>,
    on_click: impl Fn(&mut SubtitleSyncView, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(ElementId::Name(id.into()))
        .h(px(24.0))
        .px(px(10.0))
        .rounded_md()
        .bg(rgb(SURFACE_ALT))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.0))
        .text_color(rgb(TEXT))
        .cursor_pointer()
        .hover(|style| style.bg(rgb(SURFACE_HOVER)).text_color(rgb(TEXT)))
        .child(label)
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            on_click(this, cx);
        }))
}

fn ms_of(seconds: f64) -> i64 {
    (seconds * 1000.0).round() as i64
}

fn format_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60,
        ms.rem_euclid(1000)
    )
}

/// Prefer the typed character so shifted digits/symbols reach numeric drafts.
fn typed_key(keystroke: &Keystroke) -> String {
    if !keystroke.modifiers.control && !keystroke.modifiers.alt && !keystroke.modifiers.platform {
        if let Some(text) = keystroke.key_char.as_deref() {
            if text.chars().count() == 1 {
                return text.to_owned();
            }
        }
    }
    keystroke.key.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitle_sync;

    fn cue(start: f64, end: f64, text: &str) -> Cue {
        Cue {
            start,
            end,
            text: text.to_owned(),
        }
    }

    fn sample() -> SubtitleSyncView {
        let mut view = SubtitleSyncView::new();
        assert!(view.set_cues(&[
            cue(1.0, 2.0, "one"),
            cue(3.0, 4.5, "two"),
            cue(10.0, 11.0, "three"),
        ]));
        view
    }

    fn times(view: &SubtitleSyncView) -> Vec<(i64, i64)> {
        view.cues()
            .iter()
            .map(|cue| (ms_of(cue.start), ms_of(cue.end)))
            .collect()
    }

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    #[test]
    fn actions_emit_events_and_keep_the_draft_in_sync() {
        let mut view = sample();
        assert!(view.shift(50));
        assert_eq!(times(&view)[0], (1050, 2050));
        assert!(view.scale(2.0));
        assert_eq!(times(&view)[0], (2100, 4100));
        assert!(view.edit_cue(1, 3_500, 4_000));
        assert_eq!(times(&view)[1], (3500, 4000));
        view.export(SubtitleFormat::Vtt);
        view.apply();
        view.close();

        assert_eq!(
            view.events(),
            vec![
                SubtitleSyncEvent::Shift(50),
                SubtitleSyncEvent::Scale(2.0),
                SubtitleSyncEvent::EditCue {
                    index: 1,
                    start_ms: 3500,
                    end_ms: 4000,
                },
                SubtitleSyncEvent::Export(SubtitleFormat::Vtt),
                SubtitleSyncEvent::Apply,
                SubtitleSyncEvent::Close,
            ]
        );
        assert!(view
            .export_text(SubtitleFormat::Srt)
            .contains("00:00:02,100"));
    }

    #[test]
    fn navigation_tracks_cursor_and_current_cue() {
        let mut view = sample();
        assert_eq!(view.cursor(), Some(0));
        assert_eq!(view.current_cue(), None);

        assert!(view.handle_key(&key("down")));
        assert!(view.handle_key(&key("down")));
        assert_eq!(view.cursor(), Some(2));
        assert!(view.handle_key(&key("down")));
        assert_eq!(view.cursor(), Some(2), "clamped at the end");
        assert!(view.handle_key(&key("pageup")));
        assert_eq!(view.cursor(), Some(0));
        assert!(view.handle_key(&key("end")));
        assert_eq!(view.cursor(), Some(2));

        view.set_current_time(3.2);
        assert_eq!(view.current_cue(), Some(1));
        assert_eq!(view.current_ms(), 3200);
        assert!(!view.handle_key(&key("f5")), "other keys bubble");

        assert!(view.handle_key(&key("escape")));
        assert!(matches!(
            view.events().pop(),
            Some(SubtitleSyncEvent::Close)
        ));
    }

    #[test]
    fn shift_buttons_and_scale_field_apply_and_report() {
        let mut view = sample();
        for delta in [-500, -100, -50, 50, 100, 500] {
            assert!(view.shift(delta));
        }
        assert_eq!(
            view.events(),
            [-500, -100, -50, 50, 100, 500]
                .into_iter()
                .map(SubtitleSyncEvent::Shift)
                .collect::<Vec<_>>()
        );
        assert_eq!(times(&view)[0], (1000, 2000));

        view.set_scale_text("1.5");
        assert_eq!(view.scale_factor(), Some(1.5));
        assert!(view.handle_key(&key("tab")));
        assert!(view.handle_key(&key("enter")));
        assert_eq!(times(&view)[0], (1500, 3000));
        assert!(matches!(
            view.events().pop(),
            Some(SubtitleSyncEvent::Scale(1.5))
        ));

        view.set_scale_text("nope");
        assert!(!view.scale(f64::NAN));
        assert!(view.error().is_some());
        view.set_scale_text("1.0");
    }

    #[test]
    fn undo_redo_and_reset_report_only_real_changes() {
        let mut view = sample();
        assert!(!view.undo());
        assert!(!view.redo());
        assert!(!view.reset());
        assert!(view.events().is_empty());

        assert!(view.shift(100));
        assert!(view.handle_key(&key("ctrl-z")));
        assert_eq!(times(&view)[0], (1000, 2000));
        assert!(view.handle_key(&key("ctrl-y")));
        assert_eq!(times(&view)[0], (1100, 2100));
        assert!(view.handle_key(&key("ctrl-z")));
        assert_eq!(times(&view)[0], (1000, 2000));
        assert!(view.shift(250));
        assert!(view.reset());
        assert!(!view.is_dirty());
        assert_eq!(
            view.events(),
            vec![
                SubtitleSyncEvent::Shift(100),
                SubtitleSyncEvent::Undo,
                SubtitleSyncEvent::Redo,
                SubtitleSyncEvent::Undo,
                SubtitleSyncEvent::Shift(250),
                SubtitleSyncEvent::Reset,
            ]
        );
    }

    #[test]
    fn warnings_are_reported_in_text_and_diff() {
        let mut view = sample();
        assert!(view.warning_lines().is_empty());
        assert!(view.edit_cue(1, 1_500, 4_000));
        let warnings = view.warning_lines();
        assert_eq!(warnings, vec!["Cue 1 overlaps cue 2".to_owned()]);
        assert_eq!(view.diff().overlap_warnings, 1);

        assert!(view.edit_cue(1, 500, 1_000));
        assert_eq!(
            view.warning_lines(),
            vec!["Cue 2 starts before cue 1".to_owned()]
        );
    }

    #[test]
    fn cue_field_edits_commit_and_cancel() {
        let mut view = sample();
        assert!(view.begin_edit(1, TimeField::Start));
        assert!(view.handle_key(&key("ctrl-a")));
        for c in "3250".chars() {
            assert!(view.handle_key(&key(&c.to_string())));
        }
        assert!(view.handle_key(&key("enter")));
        assert_eq!(times(&view)[1], (3250, 4500));
        assert!(matches!(
            view.events().pop(),
            Some(SubtitleSyncEvent::EditCue {
                index: 1,
                start_ms: 3250,
                end_ms: 4500
            })
        ));

        assert!(view.begin_edit(0, TimeField::End));
        assert!(view.handle_key(&key("escape")));
        assert_eq!(times(&view)[0], (1000, 2000));
        assert!(view.events().is_empty());
    }

    #[test]
    fn empty_state_is_inert_but_still_reports_intents() {
        let mut view = SubtitleSyncView::new();
        assert!(view.is_empty());
        assert_eq!(view.cursor(), None);
        assert_eq!(view.current_cue(), None);
        assert!(view.warnings().is_empty());
        assert!(view.diff().to_string().contains("0/0 cues changed"));
        assert_eq!(view.export_text(SubtitleFormat::Srt), "");

        assert!(!view.handle_key(&key("down")));
        assert!(!view.begin_edit(0, TimeField::Start));
        assert!(!view.undo() && !view.redo() && !view.reset());
        assert!(view.shift(50));
        assert!(view.scale(2.0));
        view.export(SubtitleFormat::Ass);
        assert!(view.handle_key(&key("escape")));
        assert_eq!(
            view.events(),
            vec![
                SubtitleSyncEvent::Shift(50),
                SubtitleSyncEvent::Scale(2.0),
                SubtitleSyncEvent::Export(SubtitleFormat::Ass),
                SubtitleSyncEvent::Close,
            ]
        );
    }

    #[test]
    fn host_feed_validation_keeps_the_last_good_snapshot() {
        let mut view = sample();
        assert!(!view.set_cues(&[cue(2.0, 1.0, "invalid")]));
        assert_eq!(view.len(), 3);
        assert!(view.error().is_some());
        assert!(view.set_cues(&[cue(5.0, 6.0, "replacement")]));
        assert_eq!(times(&view), vec![(5000, 6000)]);
        assert_eq!(view.cursor(), Some(0));
        assert!(view.events().is_empty());
        assert_eq!(format_ms(3_661_005), "01:01:01.005");
    }

    #[test]
    fn out_of_range_actions_refuse_without_events() {
        let mut view = sample();
        assert!(!view.shift(subtitle_sync::MAX_SHIFT_MS + 1));
        assert!(!view.scale(subtitle_sync::MAX_SCALE + 1.0));
        assert!(!view.edit_cue(3, 0, 1));
        assert!(view.error().is_some());
        assert!(view.events().is_empty());
    }
}

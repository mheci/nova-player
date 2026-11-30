//! Host-driven GPUI playlist / queue panel.
//!
//! The view owns presentation, selection and keyboard navigation and queues
//! [`PlaylistEvent`] values for the host. The host owns the real queue, playback
//! and file I/O and drains the queue with [`PlaylistView::events`]. Nothing here
//! opens media, writes a playlist or touches the filesystem.

use std::path::{Path, PathBuf};

use gpui::prelude::*;
use gpui::{div, px, rgb, ClickEvent, Context, ElementId, FontWeight, Keystroke, Render, Window};

use crate::library_ui::{KeyStep, SelectModifiers};
use crate::playback_session::{QueueItem, RepeatMode};
use crate::playlist_io::M3uEntry;
use crate::playlist_ui::{self, ActionKind, PlaylistRow, PlaylistUi};
use crate::text_edit::{self, KeyEdit, TextEditState};

pub use crate::playlist_ui::SortMode;

const SURFACE: u32 = 0x151518;
const BORDER: u32 = 0x2a2a32;
const TEXT: u32 = 0xe8e8ec;
const MUTED: u32 = 0x8b8b95;
const ACCENT: u32 = 0x7aa2ff;
const DANGER: u32 = 0xff9aa2;
const FONT: &str = "Segoe UI";
const ICON_FONT: &str = "Segoe Fluent Icons";
const ICON_QUEUE: &str = "\u{e8fd}";
const PAGE_SIZE: usize = 12;
/// Only a window of rows is built per render; the full queue stays in the model.
const RENDER_WINDOW: usize = 48;

/// Host actions requested by the panel. No action is performed by the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaylistEvent {
    Play(usize),
    Remove(Vec<usize>),
    Reorder { from: usize, to: usize },
    ClearExceptCurrent,
    Sort(SortMode),
    CycleRepeat,
    ToggleShuffle,
    SaveAs,
    Load,
    Close,
}

pub struct PlaylistView {
    ui: PlaylistUi,
    filter: TextEditState,
    editing: bool,
    playing: bool,
    shuffle_seed: u64,
    sort_mode: SortMode,
    events: Vec<PlaylistEvent>,
}

impl Default for PlaylistView {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaylistView {
    pub fn new() -> Self {
        Self {
            ui: PlaylistUi::new(Vec::new(), 0),
            filter: TextEditState::with_limits(
                "Filter title or location",
                text_edit::DEFAULT_MAX_BYTES,
                text_edit::DEFAULT_MAX_CHARS,
            ),
            editing: false,
            playing: false,
            shuffle_seed: 0,
            sort_mode: SortMode::Title,
            events: Vec::new(),
        }
    }

    // ---- host feeds -----------------------------------------------------------

    /// Replace the queue snapshot. Durations and missing flags are keyed to the
    /// old items and are dropped; the host must supply them again.
    pub fn set_queue(&mut self, items: Vec<QueueItem>, current_index: usize) {
        let filter = self.ui.filter().to_owned();
        let repeat = self.ui.repeat();
        let shuffle = self.ui.shuffle();
        self.ui = PlaylistUi::new(items, current_index);
        self.ui.set_playing(self.playing);
        self.ui.set_repeat(repeat);
        self.ui.set_shuffle(shuffle, self.shuffle_seed);
        self.ui.set_filter(&filter);
    }

    /// Duration for a queue index, in seconds; negative clears it.
    pub fn set_duration(&mut self, index: usize, seconds: f64) -> bool {
        self.ui.set_duration(index, seconds)
    }

    /// Mark (or unmark) a queue index that failed to open.
    pub fn set_missing(&mut self, index: usize, missing: bool) -> bool {
        self.ui.set_missing(index, missing)
    }

    /// Mark the current row as playing. Never starts or stops playback.
    pub fn set_playing(&mut self, playing: bool) {
        self.playing = playing;
        self.ui.set_playing(playing);
    }

    pub fn set_repeat(&mut self, repeat: RepeatMode) {
        self.ui.set_repeat(repeat);
    }

    pub fn set_shuffle(&mut self, shuffle: bool, seed: u64) {
        self.shuffle_seed = seed;
        self.ui.set_shuffle(shuffle, seed);
    }

    /// Replace the filter draft without generating an event.
    pub fn set_filter_text(&mut self, text: &str) {
        self.filter.set_text(text);
        self.ui.set_filter(text);
        self.editing = false;
    }

    // ---- read side ------------------------------------------------------------

    pub fn events(&mut self) -> Vec<PlaylistEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn rows(&self) -> Vec<PlaylistRow> {
        self.ui.rows()
    }

    pub fn len(&self) -> usize {
        self.ui.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ui.is_empty()
    }

    pub fn current_index(&self) -> usize {
        self.ui.current_index()
    }

    pub fn cursor(&self) -> Option<usize> {
        self.ui.cursor()
    }

    pub fn selected_indices(&self) -> Vec<usize> {
        self.ui.selected_indices()
    }

    pub fn filter(&self) -> &str {
        self.filter.text()
    }

    pub fn is_editing_filter(&self) -> bool {
        self.editing
    }

    pub fn repeat(&self) -> RepeatMode {
        self.ui.repeat()
    }

    pub fn repeat_label(&self) -> &'static str {
        self.ui.repeat_label()
    }

    pub fn shuffle(&self) -> bool {
        self.ui.shuffle()
    }

    pub fn shuffle_label(&self) -> &'static str {
        self.ui.shuffle_label()
    }

    pub fn sort_label(&self) -> &'static str {
        match self.sort_mode {
            SortMode::Title => "Title",
            SortMode::Path => "Path",
            SortMode::Duration => "Duration",
        }
    }

    pub fn context_actions(&self) -> Vec<playlist_ui::Action> {
        self.ui.context_actions()
    }

    /// Suggested save path for the host to pass to `playlist_io::export_m3u8`.
    pub fn save_playlist_path(&self, base: &Path, name: &str) -> Option<PathBuf> {
        self.ui.save_playlist_path(base, name)
    }

    /// Export data for the host; this never reads or writes a file.
    pub fn playlist_entries(&self) -> Vec<M3uEntry> {
        self.ui.playlist_entries()
    }

    // ---- host actions ---------------------------------------------------------

    pub fn play_current(&mut self) -> bool {
        let Some(index) = self.ui.activate_current() else {
            return false;
        };
        self.events.push(PlaylistEvent::Play(index));
        true
    }

    pub fn remove_selected(&mut self) -> bool {
        let rows = self.ui.rows();
        let mut indices: Vec<usize> = rows
            .iter()
            .filter(|row| row.selected)
            .map(|row| row.index)
            .collect();
        if indices.is_empty() {
            indices.extend(
                self.ui
                    .cursor()
                    .and_then(|pos| rows.get(pos))
                    .map(|row| row.index),
            );
        }
        if indices.is_empty() {
            return false;
        }
        if rows.iter().any(|row| row.selected) {
            self.ui.remove_selected();
        } else {
            self.ui.remove(indices[0]);
        }
        self.events.push(PlaylistEvent::Remove(indices));
        true
    }

    pub fn move_active(&mut self, up: bool) -> bool {
        let Some(from) = self.active_queue_index() else {
            return false;
        };
        let to = if up { from.saturating_sub(1) } else { from + 1 };
        if to == from || to >= self.ui.len() || !self.ui.move_active_to(to) {
            return false;
        }
        self.events.push(PlaylistEvent::Reorder { from, to });
        true
    }

    pub fn clear_except_current(&mut self) -> bool {
        if !self.ui.clear_except_current() {
            return false;
        }
        self.events.push(PlaylistEvent::ClearExceptCurrent);
        true
    }

    pub fn sort_by(&mut self, mode: SortMode) -> bool {
        if self.ui.is_empty() {
            return false;
        }
        self.sort_mode = mode;
        self.ui.sort(mode);
        self.events.push(PlaylistEvent::Sort(mode));
        true
    }

    pub fn cycle_sort(&mut self) -> bool {
        let next = match self.sort_mode {
            SortMode::Title => SortMode::Path,
            SortMode::Path => SortMode::Duration,
            SortMode::Duration => SortMode::Title,
        };
        self.sort_by(next)
    }

    pub fn cycle_repeat(&mut self) -> bool {
        self.ui.cycle_repeat();
        self.events.push(PlaylistEvent::CycleRepeat);
        true
    }

    pub fn toggle_shuffle(&mut self) -> bool {
        self.shuffle_seed = self.shuffle_seed.wrapping_add(1);
        let shuffle = !self.ui.shuffle();
        self.ui.set_shuffle(shuffle, self.shuffle_seed);
        self.events.push(PlaylistEvent::ToggleShuffle);
        true
    }

    pub fn save_as(&mut self) -> bool {
        self.events.push(PlaylistEvent::SaveAs);
        true
    }

    pub fn load(&mut self) -> bool {
        self.events.push(PlaylistEvent::Load);
        true
    }

    pub fn close(&mut self) -> bool {
        self.events.push(PlaylistEvent::Close);
        true
    }

    // ---- keyboard -------------------------------------------------------------

    /// Consume a keystroke when the panel owns it. Navigation, selection and
    /// filter editing change only local state; every playback or queue mutation
    /// is returned through [`PlaylistView::events`].
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        let key = keystroke.key.as_str();
        let ctrl = keystroke.modifiers.control;
        let shift = keystroke.modifiers.shift;

        if ctrl && !keystroke.modifiers.alt && key.eq_ignore_ascii_case("f") {
            self.editing = true;
            return true;
        }
        if self.editing {
            match key {
                "escape" | "esc" => {
                    self.filter.cancel();
                    let _ = self.filter.take_event();
                    self.ui.set_filter(self.filter.committed());
                    self.editing = false;
                    return true;
                }
                "enter" | "return" => {
                    self.filter.submit();
                    let _ = self.filter.take_event();
                    self.editing = false;
                    return true;
                }
                "up" | "down" | "pageup" | "pagedown" => self.editing = false,
                _ => {
                    let edit = text_edit::key_edit(&search_key(keystroke), ctrl, shift);
                    if edit == KeyEdit::None
                        || matches!(edit, KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste)
                    {
                        return false;
                    }
                    self.filter.apply(edit, "");
                    self.ui.set_filter(self.filter.text());
                    return true;
                }
            }
        }

        if ctrl && matches!(key, "up" | "down") {
            return self.move_active(key == "up");
        }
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
            if self.ui.rows().is_empty() {
                return false;
            }
            self.ui.move_cursor(step, PAGE_SIZE);
            if shift {
                self.ui.select_current(SelectModifiers {
                    control: false,
                    shift: true,
                });
            }
            return true;
        }
        match key {
            "enter" | "return" => self.play_current(),
            "delete" => self.remove_selected(),
            "escape" | "esc" => self.close(),
            "a" if ctrl => {
                self.ui.select_all();
                true
            }
            _ => false,
        }
    }

    fn active_queue_index(&self) -> Option<usize> {
        let rows = self.ui.rows();
        let pos = self
            .ui
            .cursor()
            .or_else(|| self.ui.selected_indices().first().copied())?;
        rows.get(pos).map(|row| row.index)
    }
}

impl Render for PlaylistView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(SURFACE))
            .text_color(rgb(TEXT))
            .font_family(FONT)
            .child(self.header(cx))
            .child(self.filter_bar(cx))
            .child(self.body(cx))
            .child(self.footer(cx))
    }
}

impl PlaylistView {
    fn header(&self, cx: &mut Context<Self>) -> gpui::Div {
        let current = if self.ui.is_empty() {
            0
        } else {
            self.ui.current_index() + 1
        };
        div()
            .h(px(46.0))
            .flex_shrink_0()
            .px(px(14.0))
            .border_b_1()
            .border_color(rgb(BORDER))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .font_family(ICON_FONT)
                            .text_size(px(13.0))
                            .text_color(rgb(0xa9a9b3))
                            .child(ICON_QUEUE),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Playlist"),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(MUTED))
                            .child(format!("{current} / {}", self.ui.len())),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(button(
                        cx,
                        "playlist-repeat",
                        format!("Repeat {}", self.ui.repeat_label()),
                        self.ui.repeat() != RepeatMode::Off,
                        true,
                        PlaylistView::cycle_repeat,
                    ))
                    .child(button(
                        cx,
                        "playlist-shuffle",
                        format!("Shuffle {}", self.ui.shuffle_label()),
                        self.ui.shuffle(),
                        true,
                        PlaylistView::toggle_shuffle,
                    ))
                    .child(button(
                        cx,
                        "playlist-close",
                        "×",
                        false,
                        true,
                        PlaylistView::close,
                    )),
            )
    }

    fn filter_bar(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let text = self.filter.text().to_owned();
        let cursor = self.filter.cursor();
        let display = if self.editing && !text.is_empty() {
            format!("{}|{}", &text[..cursor], &text[cursor..])
        } else if text.is_empty() {
            self.filter.placeholder().to_owned()
        } else {
            text.clone()
        };
        let mut field = div()
            .id("playlist-filter")
            .h(px(36.0))
            .mx(px(10.0))
            .mt(px(8.0))
            .px(px(10.0))
            .rounded_md()
            .bg(rgb(0x1a1a20))
            .border_1()
            .border_color(if self.editing {
                rgb(ACCENT)
            } else {
                rgb(BORDER)
            })
            .flex()
            .items_center()
            .gap(px(8.0))
            .cursor_text()
            .on_click(cx.listener(|this, _, _, cx| {
                this.editing = true;
                cx.notify();
            }))
            .child(
                div()
                    .font_family(ICON_FONT)
                    .text_size(px(12.0))
                    .text_color(rgb(MUTED))
                    .child(ICON_QUEUE),
            )
            .child(
                div()
                    .flex_1()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(12.0))
                    .text_color(if text.is_empty() {
                        rgb(MUTED)
                    } else {
                        rgb(TEXT)
                    })
                    .child(display),
            );
        if !text.is_empty() {
            field = field.child(
                div()
                    .id("playlist-filter-clear")
                    .text_size(px(14.0))
                    .text_color(rgb(MUTED))
                    .cursor_pointer()
                    .child("×")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_filter_text("");
                        cx.notify();
                    })),
            );
        }
        field
    }

    fn body(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        if self.ui.rows().is_empty() {
            let no_matches = !self.ui.is_empty();
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .p(px(24.0))
                .text_center()
                .child(
                    div()
                        .text_size(px(16.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(if no_matches {
                            "No matches"
                        } else {
                            "Playlist is empty"
                        }),
                )
                .child(
                    div()
                        .max_w(px(280.0))
                        .text_size(px(11.0))
                        .text_color(rgb(MUTED))
                        .child(if no_matches {
                            "Change the filter to see queued items."
                        } else {
                            "The host has not supplied any queue items."
                        }),
                )
                .into_any_element();
        }
        self.list(cx).into_any_element()
    }

    fn list(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let rows = self.ui.rows();
        let start = self
            .ui
            .cursor()
            .unwrap_or(0)
            .saturating_sub(PAGE_SIZE / 2)
            .min(rows.len().saturating_sub(1));
        let end = (start + RENDER_WINDOW).min(rows.len());
        let mut list = div()
            .id("playlist-list")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .px(px(6.0))
            .py(px(6.0));
        if start > 0 {
            list = list.child(spacer(format!("{start} above")));
        }
        for (offset, row) in rows[start..end].iter().enumerate() {
            list = list.child(self.row(cx, start + offset, row));
        }
        if end < rows.len() {
            list = list.child(spacer(format!("{} more", rows.len() - end)));
        }
        list
    }

    fn row(
        &self,
        cx: &mut Context<Self>,
        pos: usize,
        row: &PlaylistRow,
    ) -> gpui::Stateful<gpui::Div> {
        let index = row.index;
        let selected = row.selected;
        let current = row.current;
        div()
            .id(ElementId::named_usize("playlist-row", index))
            .h(px(38.0))
            .px(px(8.0))
            .rounded_md()
            .flex()
            .items_center()
            .gap(px(8.0))
            .bg(if selected {
                rgb(0x2a3347)
            } else if current {
                rgb(0x232a3a)
            } else {
                rgb(SURFACE)
            })
            .text_size(px(12.0))
            .cursor_pointer()
            .hover(|style| {
                style.bg(if selected {
                    rgb(0x313b52)
                } else {
                    rgb(0x22222a)
                })
            })
            .child(
                div()
                    .w(px(18.0))
                    .text_size(px(9.5))
                    .text_color(rgb(MUTED))
                    .child(format!("{}", index + 1)),
            )
            .child(div().w(px(3.0)).h(px(16.0)).rounded_full().bg(if current {
                rgb(ACCENT)
            } else {
                rgb(0x2a2a32)
            }))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(if current { rgb(TEXT) } else { rgb(0xc0c0c8) })
                    .child(row.title.clone()),
            )
            .child(
                div()
                    .w(px(130.0))
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_size(px(10.0))
                    .text_color(rgb(MUTED))
                    .child(row.location.clone()),
            )
            .child(
                div()
                    .w(px(42.0))
                    .text_size(px(10.0))
                    .text_color(rgb(MUTED))
                    .child(row.duration_label.clone()),
            )
            .when(row.missing, |this| {
                this.child(
                    div()
                        .w(px(10.0))
                        .text_size(px(11.0))
                        .text_color(rgb(DANGER))
                        .child("!"),
                )
            })
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                let modifiers = event.modifiers();
                this.ui.select_index(
                    pos,
                    SelectModifiers {
                        control: modifiers.control,
                        shift: modifiers.shift,
                    },
                );
                if event.click_count() >= 2 {
                    this.play_current();
                }
                cx.notify();
            }))
    }

    fn footer(&self, cx: &mut Context<Self>) -> gpui::Div {
        let actions = self.ui.context_actions();
        let enabled = |kind| {
            actions
                .iter()
                .any(|action| action.kind == kind && action.enabled)
        };
        div()
            .h(px(32.0))
            .flex_shrink_0()
            .px(px(10.0))
            .border_t_1()
            .border_color(rgb(BORDER))
            .flex()
            .items_center()
            .gap(px(5.0))
            .child(button(
                cx,
                "playlist-play",
                "Play",
                false,
                enabled(ActionKind::Play),
                PlaylistView::play_current,
            ))
            .child(button(
                cx,
                "playlist-up",
                "↑",
                false,
                enabled(ActionKind::MoveUp),
                |this| this.move_active(true),
            ))
            .child(button(
                cx,
                "playlist-down",
                "↓",
                false,
                enabled(ActionKind::MoveDown),
                |this| this.move_active(false),
            ))
            .child(button(
                cx,
                "playlist-remove",
                "Remove",
                false,
                enabled(ActionKind::Remove),
                PlaylistView::remove_selected,
            ))
            .child(button(
                cx,
                "playlist-clear",
                "Clear",
                false,
                enabled(ActionKind::ClearExceptCurrent),
                PlaylistView::clear_except_current,
            ))
            .child(button(
                cx,
                "playlist-sort",
                format!("Sort: {}", self.sort_label()),
                false,
                !self.ui.is_empty(),
                PlaylistView::cycle_sort,
            ))
            .child(button(
                cx,
                "playlist-save",
                "Save",
                false,
                enabled(ActionKind::SavePlaylist),
                PlaylistView::save_as,
            ))
            .child(button(
                cx,
                "playlist-load",
                "Load",
                false,
                enabled(ActionKind::LoadPlaylist),
                PlaylistView::load,
            ))
            .child(div().flex_1())
            .child(
                div()
                    .text_size(px(8.5))
                    .text_color(rgb(0x74747e))
                    .child("↑↓ Nav · Ctrl+↑↓ Move · Enter Play · Del Remove · Esc Close"),
            )
    }
}

fn button(
    cx: &mut Context<PlaylistView>,
    id: &'static str,
    label: impl Into<String>,
    active: bool,
    enabled: bool,
    action: fn(&mut PlaylistView) -> bool,
) -> gpui::Stateful<gpui::Div> {
    let base = div()
        .id(id)
        .h(px(22.0))
        .px(px(6.0))
        .rounded_md()
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(9.5))
        .text_color(if !enabled {
            rgb(0x6f6f78)
        } else if active {
            rgb(0x101018)
        } else {
            rgb(0xc6c6cf)
        })
        .bg(if !enabled {
            rgb(0x1c1c22)
        } else if active {
            rgb(ACCENT)
        } else {
            rgb(0x22222a)
        })
        .child(label.into());
    if enabled {
        base.cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                action(this);
                cx.notify();
            }))
    } else {
        base
    }
}

fn spacer(label: String) -> gpui::Div {
    div()
        .h(px(18.0))
        .px(px(8.0))
        .flex()
        .items_center()
        .text_size(px(9.5))
        .text_color(rgb(MUTED))
        .child(label)
}

/// Prefer the typed character over the key name while editing.
fn search_key(keystroke: &Keystroke) -> String {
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
    use crate::library_ui::SelectModifiers as Mods;

    fn items(names: &[&str]) -> Vec<QueueItem> {
        names
            .iter()
            .map(|name| QueueItem::from_location(*name))
            .collect()
    }

    fn view(names: &[&str], current: usize) -> PlaylistView {
        let mut view = PlaylistView::new();
        view.set_queue(items(names), current);
        view
    }

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn locations(view: &PlaylistView) -> Vec<String> {
        view.rows().into_iter().map(|row| row.location).collect()
    }

    #[test]
    fn events_are_queued_in_order_and_drained() {
        let mut view = view(&["a.mp4", "b.mp4", "c.mp4"], 0);
        assert!(view.handle_key(&key("down")));
        assert!(view.play_current());
        assert!(view.remove_selected());
        assert!(view.clear_except_current());
        assert!(view.cycle_repeat());
        assert!(view.toggle_shuffle());
        assert!(view.sort_by(SortMode::Title));
        assert!(view.save_as());
        assert!(view.load());
        assert!(view.close());

        assert_eq!(
            view.events(),
            vec![
                PlaylistEvent::Play(1),
                PlaylistEvent::Remove(vec![1]),
                PlaylistEvent::ClearExceptCurrent,
                PlaylistEvent::CycleRepeat,
                PlaylistEvent::ToggleShuffle,
                PlaylistEvent::Sort(SortMode::Title),
                PlaylistEvent::SaveAs,
                PlaylistEvent::Load,
                PlaylistEvent::Close,
            ]
        );
        assert!(view.events().is_empty());
    }

    #[test]
    fn navigation_covers_arrows_home_end_and_pages() {
        let names: Vec<String> = (0..40).map(|i| format!("f{i}.mp4")).collect();
        let mut view = view(&names.iter().map(String::as_str).collect::<Vec<_>>(), 0);
        assert_eq!(view.cursor(), None);
        assert!(view.handle_key(&key("down")));
        assert_eq!(view.cursor(), Some(1));
        assert!(view.handle_key(&key("up")));
        assert_eq!(view.cursor(), Some(0));
        assert!(view.handle_key(&key("up")));
        assert!(view.handle_key(&key("end")));
        assert_eq!(view.cursor(), Some(39));
        assert!(view.handle_key(&key("home")));
        assert_eq!(view.cursor(), Some(0));
        assert!(view.handle_key(&key("pagedown")));
        assert_eq!(view.cursor(), Some(12));
        assert!(view.handle_key(&key("pageup")));
        assert_eq!(view.cursor(), Some(0));
        assert!(!view.handle_key(&key("space")));
    }

    #[test]
    fn shift_and_control_selection_form_ranges_and_toggles() {
        let mut view = view(&["a", "b", "c", "d"], 0);
        view.handle_key(&key("home"));
        view.ui.select_index(0, Mods::default());
        view.handle_key(&key("shift-down"));
        assert_eq!(view.selected_indices(), vec![0, 1]);
        view.handle_key(&key("shift-down"));
        assert_eq!(view.selected_indices(), vec![1, 2]);

        view.ui.select_index(3, Mods::default());
        assert_eq!(view.selected_indices(), vec![3]);
        view.ui.select_index(
            0,
            Mods {
                control: true,
                ..Default::default()
            },
        );
        assert_eq!(view.selected_indices(), vec![0, 3]);
        view.ui.select_index(
            3,
            Mods {
                control: true,
                ..Default::default()
            },
        );
        assert_eq!(view.selected_indices(), vec![0]);
        assert!(view.handle_key(&key("ctrl-a")));
        assert_eq!(view.selected_indices().len(), 4);
    }

    #[test]
    fn control_arrows_reorder_and_emit_from_to() {
        let mut view = view(&["a.mp4", "b.mp4", "c.mp4"], 1);
        view.handle_key(&key("home"));
        view.handle_key(&key("down"));
        assert!(view.handle_key(&key("ctrl-up")));
        assert_eq!(locations(&view), vec!["b.mp4", "a.mp4", "c.mp4"]);
        assert!(view.handle_key(&key("ctrl-down")));
        assert_eq!(locations(&view), vec!["a.mp4", "b.mp4", "c.mp4"]);
        assert_eq!(
            view.events(),
            vec![
                PlaylistEvent::Reorder { from: 1, to: 0 },
                PlaylistEvent::Reorder { from: 0, to: 1 },
            ]
        );
        view.handle_key(&key("home"));
        assert!(!view.handle_key(&key("ctrl-up")));
        view.handle_key(&key("end"));
        assert!(!view.handle_key(&key("ctrl-down")));
        assert!(view.events().is_empty());
    }

    #[test]
    fn filter_typing_live_filters_and_escape_restores() {
        let mut view = view(&["alpha.mp4", "beta.mp4", "gamma.mp4"], 0);
        assert!(view.handle_key(&key("ctrl-f")));
        assert!(view.is_editing_filter());
        for character in "beta".chars() {
            assert!(view.handle_key(&key(&character.to_string())));
        }
        assert_eq!(view.filter(), "beta");
        assert_eq!(locations(&view), vec!["beta.mp4"]);
        assert!(view.handle_key(&key("escape")));
        assert!(!view.is_editing_filter());
        assert_eq!(view.filter(), "");
        assert_eq!(locations(&view).len(), 3);

        assert!(view.handle_key(&key("ctrl-f")));
        for character in "gamma".chars() {
            view.handle_key(&key(&character.to_string()));
        }
        assert!(view.handle_key(&key("enter")));
        assert_eq!(view.filter(), "gamma");
        assert_eq!(locations(&view), vec!["gamma.mp4"]);
        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.events(), vec![PlaylistEvent::Close]);
    }

    #[test]
    fn empty_queue_has_no_navigation_but_can_close() {
        let mut view = PlaylistView::new();
        assert!(view.is_empty());
        assert!(view.rows().is_empty());
        assert!(!view.handle_key(&key("down")));
        assert!(!view.handle_key(&key("enter")));
        assert!(!view.handle_key(&key("delete")));
        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.events(), vec![PlaylistEvent::Close]);
    }

    #[test]
    fn repeat_and_shuffle_display_track_host_and_local_changes() {
        let mut view = view(&["a", "b"], 0);
        assert_eq!(view.repeat_label(), "Off");
        assert_eq!(view.shuffle_label(), "Off");
        assert!(view.cycle_repeat());
        assert_eq!(view.repeat_label(), "All");
        assert!(view.cycle_repeat());
        assert_eq!(view.repeat_label(), "One");
        assert!(view.cycle_repeat());
        assert_eq!(view.repeat_label(), "Off");
        view.set_repeat(RepeatMode::One);
        assert_eq!(view.repeat_label(), "One");
        assert!(view.toggle_shuffle());
        assert_eq!(view.shuffle_label(), "On");
        assert!(view.toggle_shuffle());
        assert_eq!(view.shuffle_label(), "Off");
        assert_eq!(
            view.events(),
            vec![
                PlaylistEvent::CycleRepeat,
                PlaylistEvent::CycleRepeat,
                PlaylistEvent::CycleRepeat,
                PlaylistEvent::ToggleShuffle,
                PlaylistEvent::ToggleShuffle,
            ]
        );
    }

    #[test]
    fn host_snapshot_reapplies_modes_and_drops_stale_metadata() {
        let mut view = view(&["a.mp4", "b.mp4"], 1);
        assert!(view.set_duration(0, 42.0));
        assert!(view.set_missing(0, true));
        view.set_playing(true);
        view.set_repeat(RepeatMode::All);
        view.set_shuffle(true, 9);
        view.set_filter_text("mp4");
        assert_eq!(view.rows()[0].duration_label, "0:42");
        assert!(view.rows()[0].missing);

        view.set_queue(items(&["x.mp4", "y.mp4"]), 1);
        assert_eq!(locations(&view), vec!["x.mp4", "y.mp4"]);
        assert_eq!(view.filter(), "mp4");
        assert_eq!(view.repeat_label(), "All");
        assert_eq!(view.shuffle_label(), "On");
        assert!(view.rows().iter().all(|row| !row.missing));
        assert_eq!(view.rows()[0].duration_label, "--:--");
        assert_eq!(view.events().len(), 0);
    }

    #[test]
    fn save_and_load_hooks_only_describe_paths_and_data() {
        let view = view(&["a.mp4", "https://user:secret@example.test/v?token=x"], 0);
        let path = view
            .save_playlist_path(Path::new("C:/playlists"), "My List")
            .unwrap();
        assert_eq!(path, Path::new("C:/playlists/My List.m3u8"));
        let entries = view.playlist_entries();
        assert_eq!(entries.len(), 2);
        assert!(entries[1].location.to_string_lossy().contains("token=x"));
        assert!(view
            .rows()
            .iter()
            .all(|row| !row.location.contains("secret")));
    }
}

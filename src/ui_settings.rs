//! Host-driven GPUI settings panel.
//!
//! The view owns only presentation, navigation and a draft; every durable
//! effect is reported as a [`SettingsEvent`] for the host to perform. It never
//! writes a settings file, touches the credential store, or holds an entity to
//! the player. [`SettingsUiState`] stays the single source of row truth.

use gpui::prelude::*;
use gpui::{
    div, list, px, rgb, App, ClickEvent, Context, ElementId, FontWeight, Keystroke, ListAlignment,
    ListState, Render, WeakEntity, Window,
};

use crate::keymap::Keymap;
use crate::settings::Settings;
use crate::settings_ui::{
    CredentialPresence, PageId, PathKind, Row, RowId, RowKind, RowValue, SettingsUiState,
};
use crate::text_edit::{self, KeyEdit, TextEditState};

use crate::palette::*;
const ICON_FONT: &str = "Segoe Fluent Icons";
const ICON_SEARCH: &str = "\u{e721}";
const ICON_CHEVRON: &str = "\u{e76c}";

/// Effects the host must carry out. The view never performs them itself.
// The host contract requires owned values in Apply; boxing would change it.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum SettingsEvent {
    /// Persist this settings snapshot and keymap; the view has already committed them.
    Apply(Settings, Keymap),
    /// Restore application defaults (host-owned).
    Reset,
    /// Dismiss the panel.
    Close,
    /// Open the host's credential editor for this row id.
    ConfigureCredential(RowId),
    /// Remove the credential behind this row id from the host's store.
    ClearCredential(RowId),
    /// Open the host's file/folder picker for this row.
    OpenPath { id: RowId, kind: PathKind },
}

#[derive(Clone, Debug)]
struct InlineEdit {
    row: RowId,
    field: TextEditState,
}

/// Everything a visible row needs to draw, captured once per frame.
struct RowSnapshot {
    row: Row,
    value: Option<RowValue>,
    focused: bool,
    dirty: bool,
    error: Option<String>,
    disabled: Option<String>,
    /// Cursor-marked display text while this row is being edited.
    edit_display: Option<String>,
}

/// GPUI shell around [`SettingsUiState`].
pub struct SettingsView {
    state: SettingsUiState,
    events: Vec<SettingsEvent>,
    search: TextEditState,
    searching: bool,
    editing: Option<InlineEdit>,
    edit_error: Option<String>,
    confirm_close: bool,
    /// Virtualized row list: only visible rows are built each frame.
    rows_list: ListState,
    /// What the list was last measured against; a change forces a re-measure.
    rows_shape: (usize, Option<RowId>, usize, usize, String),
    /// Bumped by every edit or navigation; the snapshot list is rebuilt only
    /// when this changes, not on every frame.
    rows_revision: u64,
    snapshots: Option<std::rc::Rc<Vec<RowSnapshot>>>,
    snapshots_key: (u64, usize),
}

impl SettingsView {
    pub fn new(settings: &Settings, keymap: &Keymap) -> Self {
        Self {
            state: SettingsUiState::new(settings, keymap),
            events: Vec::new(),
            search: TextEditState::with_limits(
                "Search settings",
                text_edit::DEFAULT_MAX_BYTES,
                text_edit::DEFAULT_MAX_CHARS,
            ),
            searching: false,
            editing: None,
            edit_error: None,
            confirm_close: false,
            rows_list: ListState::new(0, ListAlignment::Top, px(240.0)),
            rows_shape: (0, None, 0, 0, String::new()),
            rows_revision: 0,
            snapshots: None,
            snapshots_key: (0, 0),
        }
    }

    pub fn state(&self) -> &SettingsUiState {
        &self.state
    }

    /// Keep the keyboard-focused row inside the virtualized viewport.
    fn reveal_focused(&self) {
        self.rows_list
            .scroll_to_reveal_item(self.state.navigation().cursor);
    }

    /// Invalidate the cached row snapshots; called by every mutation path.
    fn bump_rows(&mut self) {
        self.rows_revision = self.rows_revision.wrapping_add(1);
    }

    /// Drain queued host effects in emission order.
    pub fn events(&mut self) -> Vec<SettingsEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn is_dirty(&self) -> bool {
        self.state.is_dirty()
    }

    /// True after Escape on a dirty panel: a second Escape discards and closes.
    pub fn confirming_close(&self) -> bool {
        self.confirm_close
    }

    pub fn search_text(&self) -> &str {
        self.search.text()
    }

    pub fn searching(&self) -> bool {
        self.searching
    }

    pub fn editing_row(&self) -> Option<&str> {
        self.editing.as_ref().map(|edit| edit.row.as_str())
    }

    /// Host-fed presence flags. Only booleans cross the credential boundary.
    pub fn refresh_credentials(&mut self, presence: impl IntoIterator<Item = (RowId, bool)>) {
        self.state.refresh_credentials(presence);
        self.bump_rows();
    }

    /// Host-fed keymap replacement; staged key edits are rebased onto it.
    pub fn set_keymap(&mut self, keymap: &Keymap) {
        self.state.update_keymap(keymap);
        self.bump_rows();
        if self.editing.as_ref().is_some_and(|edit| {
            self.state
                .row(&edit.row)
                .is_some_and(|row| row.kind == RowKind::Keybinding)
        }) {
            self.editing = None;
            self.edit_error = None;
        }
    }

    /// Commit staged changes. A clean or blocked panel is a no-op.
    pub fn apply(&mut self) -> bool {
        self.bump_rows();
        if !self.state.is_dirty()
            || self
                .state
                .dirty_rows()
                .iter()
                .any(|id| self.state.validation_error(id).is_some())
        {
            return false;
        }
        let applied = self.state.apply_all();
        if applied.is_empty() {
            return false;
        }
        let Ok(keymap) = self.state.committed_keymap() else {
            return false;
        };
        self.push(SettingsEvent::Apply(self.state.committed().clone(), keymap));
        self.editing = None;
        self.edit_error = None;
        self.confirm_close = false;
        true
    }

    /// Discard staged and applied changes back to the snapshot at construction.
    pub fn revert(&mut self) {
        self.state.revert_all();
        self.bump_rows();
        self.editing = None;
        self.edit_error = None;
        self.confirm_close = false;
    }

    /// Ask the host to reset defaults; persistence stays host-side.
    pub fn reset(&mut self) {
        self.bump_rows();
        self.push(SettingsEvent::Reset);
        self.confirm_close = false;
    }

    pub fn select_page(&mut self, page: PageId) {
        self.state.select_page(page);
        self.bump_rows();
        self.editing = None;
    }

    pub fn set_search_text(&mut self, query: &str) {
        self.search.set_text(query);
        self.state.set_query(query);
        self.bump_rows();
    }

    /// Stage the result of a host `OpenPath` picker on its path row.
    pub fn set_row_path(&mut self, id: &RowId, path: &str) {
        let _ = self.state.set_path(id, path);
        self.touch();
    }

    /// `true` means the panel consumed the key and the host must not dispatch it.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        let handled = self.handle_key_inner(keystroke);
        if handled {
            self.bump_rows();
        }
        handled
    }

    fn handle_key_inner(&mut self, keystroke: &Keystroke) -> bool {
        let key = keystroke.key.as_str();
        let ctrl = keystroke.modifiers.control;
        let shift = keystroke.modifiers.shift;

        if ctrl && !keystroke.modifiers.alt && key.eq_ignore_ascii_case("f") {
            self.searching = true;
            self.editing = None;
            return true;
        }

        if self.editing.is_some() {
            match key {
                "escape" | "esc" => {
                    self.cancel_edit();
                    return true;
                }
                "enter" | "return" => {
                    self.commit_edit();
                    return true;
                }
                "up" | "down" | "pageup" | "pagedown" => {
                    self.commit_edit();
                }
                _ => {
                    let edit = text_edit::key_edit(&search_key(keystroke), ctrl, shift);
                    if edit == KeyEdit::None
                        || matches!(edit, KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste)
                    {
                        return false;
                    }
                    if let Some(active) = &mut self.editing {
                        active.field.apply(edit, "");
                    }
                    self.edit_error = None;
                    return true;
                }
            }
        }

        if self.searching {
            match key {
                "escape" | "esc" => {
                    self.search.cancel();
                    let _ = self.search.take_event();
                    self.state.set_query(self.search.text());
                    self.searching = false;
                    return true;
                }
                "enter" | "return" => {
                    self.search.submit();
                    let _ = self.search.take_event();
                    self.state.set_query(self.search.text());
                    self.searching = false;
                    return true;
                }
                "up" | "down" | "pageup" | "pagedown" => {
                    self.search.submit();
                    let _ = self.search.take_event();
                    self.state.set_query(self.search.text());
                    self.searching = false;
                }
                _ => {
                    let edit = text_edit::key_edit(&search_key(keystroke), ctrl, shift);
                    if edit == KeyEdit::None
                        || matches!(edit, KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste)
                    {
                        return false;
                    }
                    self.search.apply(edit, "");
                    self.state.set_query(self.search.text());
                    self.touch();
                    return true;
                }
            }
        }

        if key == "tab" {
            if shift {
                self.state.prev_page();
            } else {
                self.state.next_page();
            }
            self.editing = None;
            return true;
        }

        match key {
            "up" => {
                self.state.move_up();
                self.reveal_focused();
                true
            }
            "down" => {
                self.state.move_down();
                self.reveal_focused();
                true
            }
            "pageup" => {
                self.state.page_up();
                self.reveal_focused();
                true
            }
            "pagedown" => {
                self.state.page_down();
                self.reveal_focused();
                true
            }
            "enter" | "return" => {
                if let Some(id) = self.state.focused_row() {
                    self.activate_row(&id);
                }
                true
            }
            "space" => match self.focused_kind() {
                Some(RowKind::Toggle) => {
                    if let Some(id) = self.state.focused_row() {
                        self.activate_row(&id);
                    }
                    true
                }
                _ => false,
            },
            "left" | "right" => match self.focused_kind() {
                Some(RowKind::Choice) => {
                    if let Some(id) = self.state.focused_row() {
                        self.cycle_choice(&id, if key == "right" { 1 } else { -1 });
                    }
                    true
                }
                _ => false,
            },
            "escape" | "esc" => {
                self.request_close();
                true
            }
            _ => self.type_to_edit(keystroke),
        }
    }

    fn focused_kind(&self) -> Option<RowKind> {
        self.state
            .focused_row()
            .and_then(|id| self.state.row(&id).map(|row| row.kind))
    }

    fn type_to_edit(&mut self, keystroke: &Keystroke) -> bool {
        let Some(id) = self.state.focused_row() else {
            return false;
        };
        if !matches!(
            self.focused_kind(),
            Some(RowKind::Text | RowKind::Number | RowKind::Path | RowKind::Keybinding)
        ) {
            return false;
        }
        if keystroke.modifiers.alt || keystroke.modifiers.platform {
            return false;
        }
        let initial = keystroke
            .key_char
            .as_deref()
            .and_then(|text| text.chars().next())
            .or_else(|| keystroke.key.chars().next())
            .filter(|c| !c.is_control() && keystroke.key.chars().count() == 1);
        if let Some(c) = initial {
            self.begin_edit(&id, Some(c));
            return true;
        }
        false
    }

    fn request_close(&mut self) {
        if self.state.is_dirty() && !self.confirm_close {
            self.confirm_close = true;
        } else {
            self.push(SettingsEvent::Close);
            self.confirm_close = false;
        }
    }

    fn touch(&mut self) {
        self.confirm_close = false;
        self.bump_rows();
    }

    fn push(&mut self, event: SettingsEvent) {
        self.events.push(event);
    }

    fn activate_row(&mut self, id: &RowId) {
        let Some(row) = self.state.row(id).cloned() else {
            return;
        };
        match row.kind {
            RowKind::Toggle => {
                let on = matches!(self.state.value(id), Some(RowValue::Toggle(value)) if value);
                self.touch();
                let _ = self.state.set_toggle(id, !on);
            }
            RowKind::Choice => self.cycle_choice(id, 1),
            RowKind::Path => {
                let kind = row.path_rule.map(|rule| rule.kind).unwrap_or(PathKind::Any);
                self.push(SettingsEvent::OpenPath {
                    id: id.clone(),
                    kind,
                });
            }
            RowKind::Text | RowKind::Number | RowKind::Keybinding => {
                self.begin_edit(id, None);
            }
            RowKind::Credential => {
                let configured = matches!(
                    self.state.value(id),
                    Some(RowValue::Credential(CredentialPresence::Configured))
                );
                if configured {
                    self.push(SettingsEvent::ClearCredential(id.clone()));
                } else {
                    self.push(SettingsEvent::ConfigureCredential(id.clone()));
                }
            }
            RowKind::Action => {
                if id == "general.restore_defaults" {
                    self.push(SettingsEvent::Reset);
                }
                // scan/test rows have no host command in this event set.
            }
        }
    }

    fn cycle_choice(&mut self, id: &RowId, step: i32) {
        let Some(row) = self.state.row(id).cloned() else {
            return;
        };
        if row.choices.is_empty() {
            return;
        }
        let current = match self.state.value(id) {
            Some(RowValue::Choice(value)) => value,
            _ => row.choices[0].clone(),
        };
        let index = row
            .choices
            .iter()
            .position(|value| value == &current)
            .unwrap_or(0);
        let next = (index as i32 + step).rem_euclid(row.choices.len() as i32) as usize;
        self.touch();
        let _ = self.state.set_choice(id, &row.choices[next]);
    }

    fn begin_edit(&mut self, id: &RowId, initial: Option<char>) {
        self.bump_rows();
        let seed = match self.state.value(id) {
            Some(RowValue::Text(text))
            | Some(RowValue::Path(text))
            | Some(RowValue::Keybinding(text))
            | Some(RowValue::Choice(text)) => text,
            Some(RowValue::Number(number)) => format!("{number}"),
            _ => String::new(),
        };
        let mut field = TextEditState::with_limits(
            "",
            text_edit::DEFAULT_MAX_BYTES,
            text_edit::DEFAULT_MAX_CHARS,
        );
        field.set_text(&seed);
        if matches!(
            self.state.row(id).map(|row| row.kind),
            Some(RowKind::Number | RowKind::Keybinding)
        ) {
            field.select_all();
        }
        if let Some(c) = initial {
            field.insert_char(c);
        }
        self.editing = Some(InlineEdit {
            row: id.clone(),
            field,
        });
        self.edit_error = None;
    }

    fn cancel_edit(&mut self) {
        self.bump_rows();
        self.editing = None;
        self.edit_error = None;
    }

    fn commit_edit(&mut self) {
        self.bump_rows();
        let Some(edit) = self.editing.as_ref() else {
            return;
        };
        let id = edit.row.clone();
        let text = edit.field.text().to_owned();
        let kind = self.state.row(&id).map(|row| row.kind);
        let number = if kind == Some(RowKind::Number) {
            match text.trim().parse::<f64>() {
                Ok(value) => Some(value),
                Err(_) => {
                    self.edit_error = Some("Enter a number".into());
                    return;
                }
            }
        } else {
            None
        };
        // The state records invalid or disabled values as per-row inline errors.
        let _ = match kind {
            Some(RowKind::Text) => self.state.set_text(&id, &text),
            Some(RowKind::Path) => self.state.set_path(&id, &text),
            Some(RowKind::Keybinding) => self.state.set_keybinding(&id, &text),
            Some(RowKind::Number) => self.state.set_number(&id, number.unwrap_or(f64::NAN)),
            _ => Ok(()),
        };
        self.cancel_edit();
        self.touch();
    }

    fn sidebar(&self, cx: &Context<Self>) -> gpui::Div {
        let mut column = div()
            .w(px(178.0))
            .flex_shrink_0()
            .bg(rgb(SURFACE))
            .border_r_1()
            .border_color(rgb(BORDER))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .p(px(10.0))
            .child(
                div()
                    .px(px(8.0))
                    .pb(px(8.0))
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(TEXT_DIM))
                    .child("SETTINGS"),
            );
        let dirty = self.state.dirty_rows_ref();
        for &page in PageId::ALL {
            let selected = self.state.navigation().page == page;
            let page_dirty = dirty
                .iter()
                .any(|id| self.state.row(id).is_some_and(|row| row.page == page));
            column = column.child(
                div()
                    .id(ElementId::Name(
                        format!("settings-page-{}", page.name()).into(),
                    ))
                    .h(px(34.0))
                    .px(px(8.0))
                    .rounded_md()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .text_size(px(12.0))
                    .text_color(if selected { rgb(TEXT) } else { rgb(TEXT_DIM) })
                    .bg(if selected {
                        rgb(SURFACE_HOVER)
                    } else {
                        rgb(SURFACE)
                    })
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(SURFACE_ALT)))
                    .child(page.label())
                    .when(page_dirty, |this| {
                        this.child(div().size(px(6.0)).rounded_full().bg(rgb(ACCENT)))
                    })
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.select_page(page);
                        cx.notify();
                    })),
            );
        }
        column
    }

    fn search_bar(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let view = cx.entity().downgrade();
        let text = self.search.text();
        let cursor = self.search.cursor();
        let display = if self.searching && !text.is_empty() {
            format!("{}|{}", &text[..cursor], &text[cursor..])
        } else if text.is_empty() {
            self.search.placeholder().to_owned()
        } else {
            text.to_owned()
        };
        let mut bar = div()
            .id("settings-search")
            .h(px(42.0))
            .m(px(12.0))
            .px(px(10.0))
            .rounded_md()
            .bg(rgb(SURFACE_ALT))
            .border_1()
            .border_color(if self.searching {
                rgb(ACCENT)
            } else {
                rgb(BORDER)
            })
            .flex()
            .items_center()
            .gap(px(8.0))
            .cursor_text()
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.searching = true;
                cx.notify();
            }))
            .child(
                div()
                    .font_family(ICON_FONT)
                    .text_size(px(13.0))
                    .text_color(rgb(TEXT_DIM))
                    .child(ICON_SEARCH),
            )
            .child(
                div()
                    .flex_1()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(12.0))
                    .text_color(if text.is_empty() {
                        rgb(TEXT_DIM)
                    } else {
                        rgb(TEXT)
                    })
                    .child(display),
            );
        if !text.is_empty() {
            bar = bar.child(button(
                "settings-search-clear".into(),
                "x",
                false,
                &view,
                |this, _| {
                    this.search.set_text("");
                    this.state.set_query("");
                    this.searching = false;
                },
            ));
        }
        bar
    }

    fn warning(&self, cx: &Context<Self>) -> gpui::Div {
        let view = cx.entity().downgrade();
        div()
            .mx(px(12.0))
            .mb(px(8.0))
            .px(px(10.0))
            .py(px(8.0))
            .rounded_md()
            .bg(rgb(SURFACE_ALT))
            .border_1()
            .border_color(rgb(DANGER))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .text_size(px(11.0))
            .text_color(rgb(DANGER))
            .child("Unsaved changes. Press Esc again to close without applying.")
            .child(button(
                "settings-close-discard".into(),
                "Discard",
                false,
                &view,
                |this, _| {
                    this.push(SettingsEvent::Close);
                    this.confirm_close = false;
                },
            ))
    }

    fn rows(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let key = (self.rows_revision, self.state.visible_rows_ref().len());
        if self.snapshots_key != key || self.snapshots.is_none() {
            let fresh = std::rc::Rc::new(self.row_snapshots());
            self.snapshots = Some(fresh);
            self.snapshots_key = key;
        }
        let snapshots = self.snapshots.clone().unwrap_or_default();
        let count = snapshots.len();
        let shape = (
            count,
            self.editing.as_ref().map(|edit| edit.row.clone()),
            self.state.dirty_rows_ref().len(),
            self.state.validation_errors_ref().len(),
            self.state.query().to_owned(),
        );
        if shape != self.rows_shape {
            self.rows_shape = shape;
            self.rows_list.reset(count);
        }
        let view = cx.entity().downgrade();
        let list = list(self.rows_list.clone(), move |index, _, _| {
            snapshots
                .get(index)
                .map(|row| Self::row_element(row, &view))
                .unwrap_or_else(|| div().into_any_element())
        })
        .flex_1()
        .w_full()
        .min_h(px(0.0));
        div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .px(px(12.0))
            .pb(px(12.0))
            .when(count == 0, |this| {
                this.child(
                    div()
                        .py(px(24.0))
                        .text_size(px(12.0))
                        .text_color(rgb(TEXT_DIM))
                        .child("No matching settings"),
                )
            })
            .when(count > 0, |this| this.child(list))
    }

    /// One display snapshot per visible row. The list builds elements from
    /// these for visible indices only, so a frame never touches all 782 rows.
    fn row_snapshots(&self) -> Vec<RowSnapshot> {
        let dirty = self.state.dirty_rows_ref();
        let errors = self.state.validation_errors_ref();
        let focused = self.state.focused_row();
        self.state
            .visible_rows_ref()
            .iter()
            .filter_map(|id| {
                let row = self.state.row(id)?.clone();
                let edit_display =
                    self.editing
                        .as_ref()
                        .filter(|edit| &edit.row == id)
                        .map(|edit| {
                            let text = edit.field.text();
                            let cursor = edit.field.cursor();
                            format!("{}|{}", &text[..cursor], &text[cursor..])
                        });
                let error = if edit_display.is_some() {
                    self.edit_error.clone().or_else(|| errors.get(id).cloned())
                } else {
                    errors.get(id).cloned()
                };
                Some(RowSnapshot {
                    value: self.state.value(id),
                    focused: focused.as_deref() == Some(id.as_str()),
                    dirty: dirty.contains(id),
                    error,
                    disabled: self.state.disabled_reason(id),
                    edit_display,
                    row,
                })
            })
            .collect()
    }

    fn row_element(snapshot: &RowSnapshot, view: &WeakEntity<SettingsView>) -> gpui::AnyElement {
        let row = &snapshot.row;
        let id = row.id.clone();
        let mut label = div()
            .flex_1()
            .min_w(px(0.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(if snapshot.disabled.is_some() {
                                rgb(TEXT_DIM)
                            } else {
                                rgb(TEXT)
                            })
                            .child(row.label.clone()),
                    )
                    .when(snapshot.dirty, |this| {
                        this.child(div().size(px(5.0)).rounded_full().bg(rgb(ACCENT)))
                    }),
            );
        if let Some(message) = &snapshot.error {
            label = label.child(
                div()
                    .text_size(px(10.0))
                    .text_color(rgb(DANGER))
                    .child(message.clone()),
            );
        } else if let Some(reason) = &snapshot.disabled {
            label = label.child(
                div()
                    .text_size(px(10.0))
                    .text_color(rgb(MUTED))
                    .child(reason.clone()),
            );
        }
        div()
            .id(ElementId::Name(format!("settings-row-{}", row.id).into()))
            .min_h(px(46.0))
            .px(px(8.0))
            .py(px(6.0))
            .border_b_1()
            .border_color(rgb(SURFACE_ALT))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .bg(if snapshot.focused {
                rgb(SURFACE_ALT)
            } else {
                rgb(SURFACE)
            })
            .cursor_pointer()
            .hover(|style| style.bg(rgb(SURFACE_ALT)))
            .on_click(weak_click(view, move |this, _| {
                this.state.focus_row(&id);
            }))
            .child(label)
            .child(Self::control(snapshot, view))
            .into_any_element()
    }

    fn control(snapshot: &RowSnapshot, view: &WeakEntity<SettingsView>) -> gpui::AnyElement {
        let row = &snapshot.row;
        let value = &snapshot.value;
        let id = row.id.clone();
        match row.kind {
            RowKind::Toggle => {
                let on = matches!(value, Some(RowValue::Toggle(true)));
                div()
                    .id(ElementId::Name(
                        format!("settings-toggle-{}", row.id).into(),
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
                    .child(div().size(px(16.0)).rounded_full().bg(if on {
                        rgb(BG)
                    } else {
                        rgb(TEXT)
                    }))
                    .on_click(weak_click(view, move |this, _| {
                        this.activate_row(&id);
                    }))
                    .into_any_element()
            }
            RowKind::Choice => {
                let current = match value {
                    Some(RowValue::Choice(value)) => value.clone(),
                    _ => row.choices.first().cloned().unwrap_or_default(),
                };
                div()
                    .id(ElementId::Name(
                        format!("settings-choice-{}", row.id).into(),
                    ))
                    .h(px(26.0))
                    .px(px(10.0))
                    .rounded_md()
                    .bg(rgb(SURFACE_ALT))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .cursor_pointer()
                    .child(div().text_size(px(11.5)).child(current))
                    .child(
                        div()
                            .font_family(ICON_FONT)
                            .text_size(px(10.0))
                            .text_color(rgb(TEXT_DIM))
                            .child(ICON_CHEVRON),
                    )
                    .on_click(weak_click(view, move |this, _| {
                        this.cycle_choice(&id, 1);
                    }))
                    .into_any_element()
            }
            RowKind::Text | RowKind::Number | RowKind::Path | RowKind::Keybinding => {
                let display = snapshot
                    .edit_display
                    .clone()
                    .unwrap_or_else(|| match value {
                        Some(RowValue::Text(text))
                        | Some(RowValue::Path(text))
                        | Some(RowValue::Keybinding(text)) => {
                            if text.is_empty() {
                                "—".to_owned()
                            } else {
                                text.clone()
                            }
                        }
                        Some(RowValue::Number(number)) => format!("{number}"),
                        _ => "—".to_owned(),
                    });
                let active = snapshot.edit_display.is_some();
                let mut field = div()
                    .id(ElementId::Name(format!("settings-field-{}", row.id).into()))
                    .h(px(26.0))
                    .min_w(px(120.0))
                    .px(px(8.0))
                    .rounded_md()
                    .bg(rgb(SURFACE_ALT))
                    .border_1()
                    .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
                    .flex()
                    .items_center()
                    .cursor_text()
                    .child(
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(11.5))
                            .text_color(rgb(TEXT))
                            .child(display),
                    )
                    .on_click(weak_click(view, move |this, _| {
                        this.begin_edit(&id, None);
                    }));
                if row.kind == RowKind::Path {
                    let kind = row.path_rule.map(|rule| rule.kind).unwrap_or(PathKind::Any);
                    let row_id = row.id.clone();
                    field = field.child(button(
                        format!("settings-browse-{}", row.id),
                        "Browse",
                        false,
                        view,
                        move |this, _| {
                            this.push(SettingsEvent::OpenPath {
                                id: row_id.clone(),
                                kind,
                            })
                        },
                    ));
                }
                field.into_any_element()
            }
            RowKind::Credential => {
                let configured = matches!(
                    value,
                    Some(RowValue::Credential(CredentialPresence::Configured))
                );
                let key = id.clone();
                let mut controls = div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(if configured {
                                rgb(ACCENT_TEXT)
                            } else {
                                rgb(TEXT_DIM)
                            })
                            .child(if configured { "Configured" } else { "Missing" }),
                    )
                    .child(button(
                        format!("settings-credential-set-{}", row.id),
                        if configured { "Change" } else { "Set" },
                        false,
                        view,
                        move |this, _| {
                            this.push(SettingsEvent::ConfigureCredential(key.clone()));
                        },
                    ));
                if configured {
                    let clear = id.clone();
                    controls = controls.child(button(
                        format!("settings-credential-clear-{}", row.id),
                        "Clear",
                        false,
                        view,
                        move |this, _| this.push(SettingsEvent::ClearCredential(clear.clone())),
                    ));
                }
                controls.into_any_element()
            }
            RowKind::Action => button(
                format!("settings-action-{}", row.id),
                "Run",
                false,
                view,
                move |this, _| this.activate_row(&id),
            )
            .into_any_element(),
        }
    }

    fn footer(&self, cx: &Context<Self>) -> gpui::Div {
        let view = cx.entity().downgrade();
        let changes = self.state.dirty_rows_ref().len();
        let summary = if changes == 0 {
            "No unsaved changes".to_owned()
        } else {
            format!(
                "{changes} unsaved change{}",
                if changes == 1 { "" } else { "s" }
            )
        };
        div()
            .px(px(12.0))
            .py(px(10.0))
            .border_t_1()
            .border_color(rgb(BORDER))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(if changes == 0 {
                        rgb(TEXT_DIM)
                    } else {
                        rgb(ACCENT_TEXT)
                    })
                    .child(summary),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(button(
                        "settings-revert".into(),
                        "Revert",
                        false,
                        &view,
                        |this, _| {
                            this.revert();
                        },
                    ))
                    .child(button(
                        "settings-reset".into(),
                        "Reset",
                        false,
                        &view,
                        |this, _| {
                            this.reset();
                        },
                    ))
                    .child(button(
                        "settings-apply".into(),
                        "Apply",
                        true,
                        &view,
                        |this, _| {
                            this.apply();
                        },
                    )),
            )
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .font_family("Geist")
            .child(self.sidebar(cx))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .child(self.search_bar(cx))
                    .when(self.confirm_close, |this| this.child(self.warning(cx)))
                    .child(self.rows(cx))
                    .child(self.footer(cx)),
            )
    }
}

fn button(
    id: String,
    label: &'static str,
    accent: bool,
    view: &WeakEntity<SettingsView>,
    on_click: impl Fn(&mut SettingsView, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let view = view.clone();
    div()
        .id(ElementId::Name(id.into()))
        .h(px(24.0))
        .px(px(10.0))
        .rounded_md()
        .bg(if accent {
            rgb(ACCENT)
        } else {
            rgb(SURFACE_ALT)
        })
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.0))
        .text_color(if accent { rgb(ON_ACCENT) } else { rgb(TEXT) })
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
        .child(label)
        .on_click(move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
            let _ = view.update(cx, |this, cx| {
                on_click(this, cx);
                cx.notify();
            });
        })
}

/// Bind a handler to a weak view handle so list items can outlive one frame.
fn weak_click(
    view: &WeakEntity<SettingsView>,
    handler: impl Fn(&mut SettingsView, &mut Context<SettingsView>) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let view = view.clone();
    move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
        let _ = view.update(cx, |this, cx| {
            handler(this, cx);
            cx.notify();
        });
    }
}

/// Prefer the typed character so shifted symbols reach the text editors.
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
    use crate::keymap::Action;

    fn make_view() -> SettingsView {
        SettingsView::new(&Settings::default(), &Keymap::new())
    }

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    #[test]
    fn apply_emits_settings_and_keymap_only_when_dirty() {
        let mut view = make_view();
        assert!(!view.apply());
        assert!(view.events().is_empty());

        view.state.focus_row("playback.muted");
        assert!(view.handle_key(&key("space")));
        assert_eq!(
            view.state().value("playback.muted"),
            Some(RowValue::Toggle(true)),
            "toggle checked"
        );
        assert!(view.apply());
        let events = view.events();
        assert_eq!(events.len(), 1);
        match &events[0] {
            SettingsEvent::Apply(settings, keymap) => {
                assert!(settings.muted);
                assert_eq!(
                    keymap.to_map(),
                    Keymap::new().to_map(),
                    "unrelated keymap unchanged"
                );
            }
            other => panic!("expected Apply, got {other:?}"),
        }
        assert!(!view.is_dirty());
        assert!(!view.apply());
        assert!(view.events().is_empty());
    }

    #[test]
    fn credentials_paths_and_reset_emit_host_events() {
        let mut view = make_view();
        view.state.select_page(crate::settings_ui::PageId::Library);
        assert!(view.handle_key(&key("enter")));
        assert!(matches!(
            view.events().pop(),
            Some(SettingsEvent::ConfigureCredential(id)) if id == "credential.tmdb"
        ));

        view.refresh_credentials([("credential.tmdb".to_owned(), true)]);
        assert!(view.handle_key(&key("enter")));
        assert!(matches!(
            view.events().pop(),
            Some(SettingsEvent::ClearCredential(id)) if id == "credential.tmdb"
        ));

        view.state.focus_row("general.mpv_path");
        assert!(view.handle_key(&key("enter")));
        assert!(matches!(
            view.events().pop(),
            Some(SettingsEvent::OpenPath {
                id,
                kind: PathKind::File
            }) if id == "general.mpv_path"
        ));
        view.set_row_path(&"general.mpv_path".to_owned(), "C:/mpv/mpv.exe");
        assert_eq!(
            view.state().value("general.mpv_path"),
            Some(RowValue::Path("C:/mpv/mpv.exe".into()))
        );
        view.state.focus_row("video.screenshot_dir");
        assert!(view.handle_key(&key("enter")));
        assert!(matches!(
            view.events().pop(),
            Some(SettingsEvent::OpenPath {
                id,
                kind: PathKind::Dir
            }) if id == "video.screenshot_dir"
        ));

        view.reset();
        assert!(matches!(view.events().pop(), Some(SettingsEvent::Reset)));
    }

    #[test]
    fn navigation_cycles_pages_and_rows_and_survives_filtering() {
        let mut view = make_view();
        assert_eq!(
            view.state().focused_row().as_deref(),
            Some("general.backend")
        );
        assert!(view.handle_key(&key("down")));
        assert_eq!(
            view.state().focused_row().as_deref(),
            Some("general.mpv_path")
        );
        assert!(view.handle_key(&key("up")));
        assert_eq!(
            view.state().focused_row().as_deref(),
            Some("general.backend")
        );
        assert!(view.handle_key(&key("tab")));
        assert_eq!(view.state().navigation().page, PageId::Playback);
        assert!(view.handle_key(&key("shift-tab")));
        assert_eq!(view.state().navigation().page, PageId::General);
        assert!(view.handle_key(&key("pagedown")));
        assert!(view.state().navigation().cursor > 0);

        assert!(view.handle_key(&key("ctrl-f")));
        for c in "mica".chars() {
            assert!(view.handle_key(&key(&c.to_string())));
        }
        assert_eq!(view.search_text(), "mica");
        assert_eq!(view.state().visible_rows(), vec!["general.mica".to_owned()]);
        assert_eq!(view.state().focused_row().as_deref(), Some("general.mica"));
        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.search_text(), "");
        assert_eq!(view.state().visible_rows().len(), 9);
    }

    #[test]
    fn escape_warns_once_then_closes_dirty_panel() {
        let mut view = make_view();
        assert!(view.handle_key(&key("escape")));
        assert!(matches!(view.events().pop(), Some(SettingsEvent::Close)));
        assert!(!view.confirming_close());

        view.state.focus_row("general.always_on_top");
        assert!(view.handle_key(&key("space")));
        assert!(view.is_dirty());
        assert!(view.handle_key(&key("escape")));
        assert!(view.confirming_close());
        assert!(view.events().is_empty(), "first escape only warns");
        assert!(view.handle_key(&key("escape")));
        assert!(matches!(view.events().pop(), Some(SettingsEvent::Close)));
        assert!(!view.confirming_close());

        view.revert();
        assert!(view.handle_key(&key("escape")));
        assert!(matches!(view.events().pop(), Some(SettingsEvent::Close)));
    }

    #[test]
    fn disabled_and_reserved_rows_cannot_stage_edits() {
        let mut view = make_view();
        view.state.focus_row("general.backend");
        assert!(view.handle_key(&key("right"))); // native disables mpv_path
        assert_eq!(
            view.state().value("general.backend"),
            Some(RowValue::Choice("native".into()))
        );
        view.state.focus_row("general.mpv_path");
        assert!(view.handle_key(&key("m")));
        assert!(view.handle_key(&key("enter")));
        assert!(!view
            .state()
            .dirty_rows()
            .contains(&"general.mpv_path".to_owned()));
        assert!(view.state().validation_error("general.mpv_path").is_some());

        let mut reserved = make_view();
        reserved.state.focus_row("mpv.osc");
        assert!(reserved.handle_key(&key("right")));
        assert!(reserved.state().validation_error("mpv.osc").is_some());
        assert!(!reserved
            .state()
            .dirty_rows()
            .contains(&"mpv.osc".to_owned()));
        assert!(!reserved.apply());
        assert!(reserved.events().is_empty());
    }

    #[test]
    fn inline_number_and_keybinding_edits_stage_values() {
        let mut view = make_view();
        view.state.focus_row("playback.volume");
        assert!(view.handle_key(&key("0")));
        assert_eq!(view.editing_row(), Some("playback.volume"));
        assert!(view.handle_key(&key(".")));
        assert!(view.handle_key(&key("5")));
        assert!(view.handle_key(&key("enter")));
        assert_eq!(
            view.state().value("playback.volume"),
            Some(RowValue::Number(0.5))
        );

        view.state.focus_row("key.screenshot");
        assert!(view.handle_key(&key("f")));
        assert!(view.handle_key(&key("1")));
        assert!(view.handle_key(&key("2")));
        assert!(view.handle_key(&key("enter")));
        assert_eq!(
            view.state().value("key.screenshot"),
            Some(RowValue::Keybinding("F12".into()))
        );
        assert!(view.apply());
        match view.events().pop() {
            Some(SettingsEvent::Apply(_, keymap)) => assert_eq!(
                keymap.binding_for(Action::Screenshot).map(|b| b.format()),
                Some("F12".to_owned())
            ),
            other => panic!("expected Apply, got {other:?}"),
        }
    }
}

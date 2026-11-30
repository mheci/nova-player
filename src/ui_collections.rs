//! Host-driven GPUI collections panel.
//!
//! The view owns presentation and queues [`CollectionsEvent`] values. The host
//! owns persistence, playback and the library snapshot: it feeds collections and
//! item metadata, drains the queue and writes changes back to the collection
//! store. Nothing here reads a database or starts a worker.

use std::collections::BTreeMap;
use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{
    div, img, px, rgb, ClickEvent, Context, ElementId, FontWeight, Keystroke, MouseButton,
    MouseDownEvent, ObjectFit, Render, Window,
};

use crate::library_collections::{Collection, SmartRule, MAX_NAME_LEN};
use crate::library_ui::{BrowserItem, BrowserRow, KeyStep, LibraryUi, SelectModifiers, ViewMode};
use crate::player::path_key;
use crate::text_edit::{self, EditEvent, KeyEdit, TextEditState};

const SURFACE: u32 = 0x151518;
const BORDER: u32 = 0x2a2a32;
const TEXT: u32 = 0xe8e8ec;
const MUTED: u32 = 0x8b8b95;
const ACCENT: u32 = 0x7aa2ff;
const ICON_FONT: &str = "Segoe Fluent Icons";
const ICON_CHECK: &str = "\u{e73e}";
const PAGE_SIZE: usize = 10;

/// Host actions requested by the panel, in the order the user produced them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CollectionsEvent {
    Create(String),
    Rename {
        id: u64,
        name: String,
    },
    Delete(u64),
    Duplicate(u64),
    Select(u64),
    AddItems {
        collection: u64,
        paths: Vec<PathBuf>,
    },
    RemoveItems {
        collection: u64,
        paths: Vec<PathBuf>,
    },
    Reorder {
        collection: u64,
        from: usize,
        to: usize,
    },
    Play(Vec<PathBuf>),
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectionsStatus<'a> {
    Empty,
    Loading,
    Error(&'a str),
    NoItems,
    Ready,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Collections,
    Items,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolAction {
    Rename,
    Duplicate,
    Delete,
    Add,
    Remove,
    MoveUp,
    MoveDown,
    ToggleGrid,
}

/// `None` collection id is a create draft; `Some` is a rename of that collection.
type NameDraft = (Option<u64>, TextEditState);

pub struct CollectionsView {
    collections: Vec<Collection>,
    /// Host-resolved membership, used for smart collections whose manual
    /// `Collection::items` are not the rows the user should see.
    membership: BTreeMap<u64, Vec<PathBuf>>,
    library_items: Vec<BrowserItem>,
    artwork: BTreeMap<PathBuf, PathBuf>,
    library_selection: Vec<PathBuf>,
    item_ui: LibraryUi,
    selected: Option<u64>,
    cursor: Option<usize>,
    focus: Focus,
    name_edit: Option<NameDraft>,
    grid: bool,
    loading: bool,
    error: Option<String>,
    events: Vec<CollectionsEvent>,
}

impl Default for CollectionsView {
    fn default() -> Self {
        Self::new()
    }
}

impl CollectionsView {
    pub fn new() -> Self {
        let mut item_ui = LibraryUi::new(Vec::new());
        item_ui.set_view(ViewMode::All);
        Self {
            collections: Vec::new(),
            membership: BTreeMap::new(),
            library_items: Vec::new(),
            artwork: BTreeMap::new(),
            library_selection: Vec::new(),
            item_ui,
            selected: None,
            cursor: None,
            focus: Focus::Collections,
            name_edit: None,
            grid: false,
            loading: false,
            error: None,
            events: Vec::new(),
        }
    }

    /// Replace the collection snapshot. Selection survives by id; stale
    /// host-resolved membership is dropped with collections that disappeared.
    pub fn set_collections(&mut self, collections: Vec<Collection>) {
        self.cursor = collections
            .iter()
            .position(|collection| self.selected == Some(collection.id))
            .or_else(|| (!collections.is_empty()).then_some(0));
        self.selected = self
            .cursor
            .and_then(|index| collections.get(index))
            .map(|collection| collection.id);
        self.membership
            .retain(|id, _| collections.iter().any(|collection| &collection.id == id));
        self.collections = collections;
        self.rebuild_items();
    }

    /// Override the displayed membership of one collection. The host computes
    /// smart-rule results and supplies them here; manual collections fall back
    /// to `Collection::items`.
    pub fn set_collection_items(&mut self, collection: u64, paths: Vec<PathBuf>) {
        self.membership.insert(collection, paths);
        if self.selected == Some(collection) {
            self.rebuild_items();
        }
    }

    /// Library metadata for the paths named by collections and by the host's
    /// library selection. Watched state and last-play time come with it.
    pub fn set_library_items(&mut self, items: Vec<BrowserItem>) {
        self.library_items = items;
        self.rebuild_items();
    }

    /// Paths currently selected in the host's library panel, offered by
    /// "Add selected" instead of duplicating the library browser here.
    pub fn set_library_selection(&mut self, paths: Vec<PathBuf>) {
        self.library_selection = paths;
    }

    pub fn set_artwork(&mut self, artwork: BTreeMap<PathBuf, PathBuf>) {
        self.artwork = artwork;
    }

    pub fn set_loading(&mut self, loading: bool) {
        self.loading = loading;
    }

    pub fn set_error(&mut self, error: Option<String>) {
        self.error = error;
    }

    pub fn set_grid(&mut self, grid: bool) {
        self.grid = grid;
    }

    pub fn status(&self) -> CollectionsStatus<'_> {
        if let Some(error) = self.error.as_deref() {
            CollectionsStatus::Error(error)
        } else if self.loading {
            CollectionsStatus::Loading
        } else if self.collections.is_empty() {
            CollectionsStatus::Empty
        } else if self.members().is_empty() || self.item_ui.visible_rows().is_empty() {
            CollectionsStatus::NoItems
        } else {
            CollectionsStatus::Ready
        }
    }

    pub fn collections(&self) -> &[Collection] {
        &self.collections
    }

    pub fn selected_collection(&self) -> Option<u64> {
        self.selected
    }

    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }

    pub fn focus(&self) -> Focus {
        self.focus
    }

    pub fn is_grid(&self) -> bool {
        self.grid
    }

    pub fn is_editing(&self) -> bool {
        self.name_edit.is_some()
    }

    pub fn name_draft(&self) -> Option<&str> {
        self.name_edit.as_ref().map(|(_, edit)| edit.text())
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Membership paths in display order.
    pub fn members(&self) -> Vec<PathBuf> {
        let Some(id) = self.selected else {
            return Vec::new();
        };
        self.membership
            .get(&id)
            .cloned()
            .or_else(|| {
                self.collection(id)
                    .map(|collection| collection.items.clone())
            })
            .unwrap_or_default()
    }

    pub fn visible_rows(&self) -> &[BrowserRow] {
        self.item_ui.visible_rows()
    }

    pub fn item_cursor(&self) -> Option<usize> {
        self.item_ui.cursor()
    }

    pub fn selected_paths(&self) -> Vec<PathBuf> {
        self.item_ui.selected_paths()
    }

    pub fn collection(&self, id: u64) -> Option<&Collection> {
        self.collections
            .iter()
            .find(|collection| collection.id == id)
    }

    /// Queue a rename/create after local validation. Invalid drafts set
    /// `error()` and produce no event so the host never persists bad names.
    pub fn create(&mut self, name: &str) -> bool {
        let name = match self.validate_name(name, None) {
            Ok(name) => name,
            Err(error) => {
                self.error = Some(error);
                return false;
            }
        };
        self.error = None;
        self.events.push(CollectionsEvent::Create(name));
        true
    }

    pub fn rename(&mut self, id: u64, name: &str) -> bool {
        if self.collection(id).is_none() {
            self.error = Some(format!("unknown collection: {id}"));
            return false;
        }
        let name = match self.validate_name(name, Some(id)) {
            Ok(name) => name,
            Err(error) => {
                self.error = Some(error);
                return false;
            }
        };
        self.error = None;
        self.events.push(CollectionsEvent::Rename { id, name });
        true
    }

    pub fn delete(&mut self, id: u64) {
        if self.collection(id).is_some() {
            self.events.push(CollectionsEvent::Delete(id));
        }
    }

    pub fn duplicate(&mut self, id: u64) {
        if self.collection(id).is_some() {
            self.events.push(CollectionsEvent::Duplicate(id));
        }
    }

    pub fn select(&mut self, id: u64) {
        let Some(index) = self.collections.iter().position(|item| item.id == id) else {
            return;
        };
        self.selected = Some(id);
        self.cursor = Some(index);
        self.focus = Focus::Collections;
        self.rebuild_items();
        self.events.push(CollectionsEvent::Select(id));
    }

    pub fn begin_create(&mut self) {
        let mut edit = TextEditState::with_limits(
            "Collection name",
            text_edit::DEFAULT_MAX_BYTES,
            text_edit::DEFAULT_MAX_CHARS,
        );
        edit.set_text("");
        self.name_edit = Some((None, edit));
        self.error = None;
    }

    /// Open the inline editor for the selected collection.
    pub fn begin_rename(&mut self) -> bool {
        let Some(id) = self.selected else {
            return false;
        };
        let Some(collection) = self.collection(id) else {
            return false;
        };
        let mut edit = TextEditState::with_limits(
            "Collection name",
            text_edit::DEFAULT_MAX_BYTES,
            text_edit::DEFAULT_MAX_CHARS,
        );
        edit.set_text(&collection.name);
        self.name_edit = Some((Some(id), edit));
        self.error = None;
        true
    }

    pub fn cancel_edit(&mut self) {
        self.name_edit = None;
        self.error = None;
    }

    /// Add host-selected library paths that are not already members.
    pub fn add_selected(&mut self) -> bool {
        let Some(collection) = self.selected else {
            return false;
        };
        if self
            .collection(collection)
            .is_some_and(|item| item.smart_rule.is_some())
        {
            return false;
        }
        let existing: std::collections::BTreeSet<String> =
            self.members().iter().map(|path| path_key(path)).collect();
        let mut paths = Vec::new();
        for path in &self.library_selection {
            let key = path_key(path);
            if !existing.contains(&key) && !paths.iter().any(|item: &PathBuf| path_key(item) == key)
            {
                paths.push(path.clone());
            }
        }
        if paths.is_empty() {
            return false;
        }
        self.events
            .push(CollectionsEvent::AddItems { collection, paths });
        true
    }

    /// Remove the selected item rows from the current collection.
    pub fn remove_selected(&mut self) -> bool {
        let Some(collection) = self.selected else {
            return false;
        };
        if self
            .collection(collection)
            .is_some_and(|item| item.smart_rule.is_some())
        {
            return false;
        }
        let paths = self.selected_paths();
        if paths.is_empty() {
            return false;
        }
        self.events
            .push(CollectionsEvent::RemoveItems { collection, paths });
        true
    }

    /// Move the first selected item one slot toward the start or the end.
    pub fn move_selected(&mut self, up: bool) -> bool {
        let Some(collection) = self.selected else {
            return false;
        };
        if self
            .collection(collection)
            .is_some_and(|item| item.smart_rule.is_some())
        {
            return false;
        }
        let members = self.members();
        let Some(first) = self.selected_paths().into_iter().find_map(|path| {
            let key = path_key(&path);
            members.iter().position(|item| path_key(item) == key)
        }) else {
            return false;
        };
        let to = if up {
            first.saturating_sub(1)
        } else {
            (first + 1).min(members.len().saturating_sub(1))
        };
        if to == first {
            return false;
        }
        self.events.push(CollectionsEvent::Reorder {
            collection,
            from: first,
            to,
        });
        true
    }

    pub fn play_selected(&mut self) -> bool {
        let mut paths = self.selected_paths();
        if paths.is_empty() {
            if let Some(index) = self.item_ui.cursor() {
                if let Some(row) = self.item_ui.visible_rows().get(index) {
                    paths = row.primary_path.clone().into_iter().collect();
                }
            }
        }
        if paths.is_empty() {
            return false;
        }
        self.events.push(CollectionsEvent::Play(paths));
        true
    }

    pub fn close(&mut self) {
        self.events.push(CollectionsEvent::Close);
    }

    pub fn events(&mut self) -> Vec<CollectionsEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn select_item(&mut self, index: usize) {
        if self.item_ui.set_cursor(index) {
            self.focus = Focus::Items;
        }
        self.item_ui.select_current(SelectModifiers::default());
    }

    /// Consume host-forwarded keyboard input. `true` means the panel used the
    /// key; host-only shortcuts pass through when this returns `false`.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        if self.name_edit.is_some() {
            return self.handle_edit_key(keystroke);
        }
        let key = keystroke.key.as_str();
        let ctrl = keystroke.modifiers.control;
        if ctrl && !keystroke.modifiers.alt && key.eq_ignore_ascii_case("n") {
            self.begin_create();
            return true;
        }
        if key == "f2" {
            return self.begin_rename();
        }
        if key == "tab" {
            self.focus = match self.focus {
                Focus::Collections => Focus::Items,
                Focus::Items => Focus::Collections,
            };
            return true;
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
            return self.move_cursor(step, keystroke.modifiers.shift);
        }
        match key {
            "enter" | "return" => match self.focus {
                Focus::Collections => {
                    let Some(id) = self
                        .cursor
                        .and_then(|index| self.collections.get(index))
                        .map(|item| item.id)
                    else {
                        return false;
                    };
                    self.select(id);
                    true
                }
                Focus::Items => self.play_selected(),
            },
            "escape" | "esc" => {
                self.close();
                true
            }
            _ => false,
        }
    }

    fn move_cursor(&mut self, step: KeyStep, shift: bool) -> bool {
        match self.focus {
            Focus::Collections => {
                if self.collections.is_empty() {
                    return false;
                }
                let last = self.collections.len() - 1;
                let current = self.cursor.unwrap_or(0);
                self.cursor = Some(match step {
                    KeyStep::Up => current.saturating_sub(1),
                    KeyStep::Down => (current + 1).min(last),
                    KeyStep::Home => 0,
                    KeyStep::End => last,
                    KeyStep::PageUp => current.saturating_sub(PAGE_SIZE),
                    KeyStep::PageDown => (current + PAGE_SIZE).min(last),
                });
                true
            }
            Focus::Items => {
                if self.item_ui.visible_rows().is_empty() {
                    return false;
                }
                self.item_ui.move_cursor(step, PAGE_SIZE);
                if shift && matches!(step, KeyStep::Up | KeyStep::Down) {
                    self.item_ui.select_current(SelectModifiers {
                        control: false,
                        shift: true,
                    });
                }
                true
            }
        }
    }

    fn handle_edit_key(&mut self, keystroke: &Keystroke) -> bool {
        let key = keystroke.key.as_str();
        let ctrl = keystroke.modifiers.control;
        let shift = keystroke.modifiers.shift;
        if matches!(key, "up" | "down" | "pageup" | "pagedown") {
            let step = match key {
                "up" => Some(KeyStep::Up),
                "down" => Some(KeyStep::Down),
                "pageup" => Some(KeyStep::PageUp),
                _ => Some(KeyStep::PageDown),
            };
            return step.is_some_and(|step| self.move_cursor(step, shift));
        }
        let edit = text_edit::key_edit(&edit_key(keystroke), ctrl, shift);
        if matches!(edit, KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste) {
            return false;
        }
        let Some((id, state)) = self.name_edit.as_mut() else {
            return false;
        };
        state.apply(edit, "");
        let event = state.take_event();
        let id = *id;
        match event {
            Some(EditEvent::Submitted(name)) => {
                self.name_edit = None;
                match id {
                    Some(id) => self.rename(id, &name),
                    None => self.create(&name),
                };
            }
            Some(EditEvent::Cancelled) => {
                self.cancel_edit();
            }
            None => {}
        }
        true
    }

    fn validate_name(&self, name: &str, ignore: Option<u64>) -> Result<String, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("collection name must not be empty".to_owned());
        }
        if name.chars().any(char::is_control) {
            return Err("collection name must not contain control characters".to_owned());
        }
        if name.chars().count() > MAX_NAME_LEN {
            return Err(format!(
                "collection name exceeds the {MAX_NAME_LEN}-character limit"
            ));
        }
        let key = name.to_lowercase();
        if self.collections.iter().any(|collection| {
            Some(collection.id) != ignore && collection.name.trim().to_lowercase() == key
        }) {
            return Err(format!("collection name already exists: {name}"));
        }
        Ok(name.to_owned())
    }

    fn rebuild_items(&mut self) {
        let by_key: BTreeMap<String, &BrowserItem> = self
            .library_items
            .iter()
            .map(|item| (path_key(&item.item.path), item))
            .collect();
        let items: Vec<BrowserItem> = self
            .members()
            .iter()
            .filter_map(|path| by_key.get(&path_key(path)))
            .map(|item| (*item).clone())
            .collect();
        self.item_ui = LibraryUi::new(items);
        self.item_ui.set_view(ViewMode::All);
    }

    fn run_tool(&mut self, action: ToolAction) {
        match action {
            ToolAction::Rename => {
                self.begin_rename();
            }
            ToolAction::Duplicate => {
                if let Some(id) = self.selected {
                    self.duplicate(id);
                }
            }
            ToolAction::Delete => {
                if let Some(id) = self.selected {
                    self.delete(id);
                }
            }
            ToolAction::Add => {
                self.add_selected();
            }
            ToolAction::Remove => {
                self.remove_selected();
            }
            ToolAction::MoveUp => {
                self.move_selected(true);
            }
            ToolAction::MoveDown => {
                self.move_selected(false);
            }
            ToolAction::ToggleGrid => self.grid = !self.grid,
        }
    }

    fn poster_for_row(&self, row: &BrowserRow) -> Option<&PathBuf> {
        row.primary_path
            .as_ref()
            .and_then(|path| self.artwork.get(path))
    }
}

impl Render for CollectionsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .bg(rgb(0x0b0b0c))
            .text_color(rgb(TEXT))
            .font_family("Segoe UI")
            .child(self.sidebar(cx))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .child(self.header(cx))
                    .child(self.content(cx))
                    .child(self.footer()),
            )
    }
}

impl CollectionsView {
    fn sidebar(&self, cx: &Context<Self>) -> gpui::Div {
        let mut panel = div()
            .w(px(206.0))
            .flex_shrink_0()
            .bg(rgb(SURFACE))
            .border_r_1()
            .border_color(rgb(BORDER))
            .flex()
            .flex_col()
            .p(px(10.0))
            .child(section_label("Collections"))
            .child(
                div()
                    .id("collections-new")
                    .mb(px(6.0))
                    .h(px(30.0))
                    .px(px(8.0))
                    .rounded_md()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0x101018))
                    .bg(rgb(ACCENT))
                    .cursor_pointer()
                    .child("New collection")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.begin_create();
                        cx.notify();
                    })),
            );
        for (index, collection) in self.collections.iter().enumerate() {
            let editing = self
                .name_edit
                .as_ref()
                .is_some_and(|(id, _)| *id == Some(collection.id));
            panel = if editing {
                panel.child(self.name_field("collections-edit-row"))
            } else {
                panel.child(self.collection_row(index, collection, cx))
            };
        }
        if self.name_edit.as_ref().is_some_and(|(id, _)| id.is_none()) {
            panel = panel.child(self.name_field("collections-create-row"));
        }
        if let Some(error) = self.error.as_deref() {
            panel = panel.child(
                div()
                    .mt(px(8.0))
                    .text_size(px(10.0))
                    .text_color(rgb(0xff9aa2))
                    .child(error.to_owned()),
            );
        }
        panel
    }

    fn collection_row(
        &self,
        index: usize,
        collection: &Collection,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let id = collection.id;
        let selected = self.selected == Some(id);
        let current = self.cursor == Some(index);
        let mut row = div()
            .id(ElementId::named_usize("collections-row", index))
            .h(px(34.0))
            .px(px(8.0))
            .rounded_md()
            .flex()
            .items_center()
            .gap(px(7.0))
            .text_size(px(11.5))
            .text_color(if selected { rgb(TEXT) } else { rgb(0xb8b8c2) })
            .bg(if selected {
                rgb(0x232a3a)
            } else if current {
                rgb(0x202029)
            } else {
                rgb(SURFACE)
            })
            .border_1()
            .border_color(if selected { rgb(ACCENT) } else { rgb(SURFACE) })
            .cursor_pointer()
            .hover(|style| style.bg(rgb(0x222229)).text_color(rgb(TEXT)))
            .child(
                div()
                    .w(px(8.0))
                    .h(px(8.0))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(rgb(color_from_label(&collection.color))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(collection.name.clone()),
            );
        if collection.smart_rule.is_some() {
            row = row.child(
                div()
                    .text_size(px(9.0))
                    .text_color(rgb(ACCENT))
                    .child("smart"),
            );
        }
        if !collection.tag.is_empty() {
            row = row.child(
                div()
                    .max_w(px(52.0))
                    .overflow_hidden()
                    .text_ellipsis()
                    .text_size(px(9.0))
                    .text_color(rgb(MUTED))
                    .child(collection.tag.clone()),
            );
        }
        row.child(
            div()
                .text_size(px(10.0))
                .text_color(rgb(MUTED))
                .child(self.membership_count(collection).to_string()),
        )
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            this.select(id);
            cx.notify();
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                this.select(id);
                cx.notify();
            }),
        )
    }

    fn membership_count(&self, collection: &Collection) -> usize {
        self.membership
            .get(&collection.id)
            .map_or(collection.items.len(), Vec::len)
    }

    fn name_field(&self, id: &'static str) -> gpui::Stateful<gpui::Div> {
        let (_, edit) = self.name_edit.as_ref().expect("name draft is open");
        let text = edit.text();
        let cursor = edit.cursor();
        let display = if text.is_empty() {
            edit.placeholder().to_owned()
        } else {
            format!("{}|{}", &text[..cursor], &text[cursor..])
        };
        div()
            .id(id)
            .h(px(32.0))
            .px(px(8.0))
            .rounded_md()
            .flex()
            .items_center()
            .bg(rgb(0x1a1a20))
            .border_1()
            .border_color(rgb(ACCENT))
            .text_size(px(11.5))
            .text_color(if text.is_empty() {
                rgb(MUTED)
            } else {
                rgb(TEXT)
            })
            .cursor_text()
            .child(display)
    }

    fn header(&self, cx: &Context<Self>) -> gpui::Div {
        let title = self
            .selected
            .and_then(|id| self.collection(id))
            .map(|collection| collection.name.clone())
            .unwrap_or_else(|| "Collections".to_owned());
        let count = self.members().len();
        let manual = self
            .selected
            .and_then(|id| self.collection(id))
            .is_some_and(|collection| collection.smart_rule.is_none());
        let mut header = div()
            .px(px(14.0))
            .py(px(10.0))
            .border_b_1()
            .border_color(rgb(BORDER))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(px(17.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(MUTED))
                            .child(format!("{count} item(s)")),
                    )
                    .child(div().flex_1())
                    .child(self.tool_button(
                        "collections-tool-add",
                        "Add selected",
                        manual && !self.library_selection.is_empty(),
                        ToolAction::Add,
                        cx,
                    ))
                    .child(self.tool_button(
                        "collections-tool-remove",
                        "Remove",
                        manual && !self.selected_paths().is_empty(),
                        ToolAction::Remove,
                        cx,
                    ))
                    .child(self.tool_button(
                        "collections-tool-up",
                        "Up",
                        manual && self.item_cursor().is_some_and(|index| index > 0),
                        ToolAction::MoveUp,
                        cx,
                    ))
                    .child(self.tool_button(
                        "collections-tool-down",
                        "Down",
                        manual && self.item_cursor().is_some_and(|index| index + 1 < count),
                        ToolAction::MoveDown,
                        cx,
                    ))
                    .child(self.tool_button(
                        "collections-tool-rename",
                        "Rename",
                        self.selected.is_some(),
                        ToolAction::Rename,
                        cx,
                    ))
                    .child(self.tool_button(
                        "collections-tool-duplicate",
                        "Duplicate",
                        self.selected.is_some(),
                        ToolAction::Duplicate,
                        cx,
                    ))
                    .child(self.tool_button(
                        "collections-tool-delete",
                        "Delete",
                        self.selected.is_some(),
                        ToolAction::Delete,
                        cx,
                    ))
                    .child(self.tool_button(
                        "collections-tool-grid",
                        if self.grid { "List" } else { "Grid" },
                        true,
                        ToolAction::ToggleGrid,
                        cx,
                    )),
            );
        if let Some(rule) = self
            .selected
            .and_then(|id| self.collection(id))
            .and_then(|item| item.smart_rule.as_ref())
        {
            header = header.child(
                div()
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded_md()
                    .bg(rgb(0x1a1a20))
                    .text_size(px(10.5))
                    .text_color(rgb(0xc6c6cf))
                    .child(format!("Smart rule: {}", smart_rule_summary(rule))),
            );
        }
        header
    }

    fn tool_button(
        &self,
        id: &'static str,
        label: &'static str,
        enabled: bool,
        action: ToolAction,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let button = div()
            .id(id)
            .h(px(26.0))
            .px(px(8.0))
            .rounded_md()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(10.5))
            .font_weight(FontWeight::SEMIBOLD)
            .child(label);
        if enabled {
            button
                .bg(rgb(0x2b3245))
                .text_color(rgb(TEXT))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(0x353e58)))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.run_tool(action);
                    cx.notify();
                }))
        } else {
            button.bg(rgb(0x202027)).text_color(rgb(MUTED))
        }
    }

    fn content(&self, cx: &Context<Self>) -> gpui::AnyElement {
        match self.status() {
            CollectionsStatus::Ready => {
                if self.grid {
                    self.items_grid(cx).into_any_element()
                } else {
                    self.items_list(cx).into_any_element()
                }
            }
            CollectionsStatus::Loading => status_panel(
                "Loading collections",
                "The host is refreshing the collection store.".to_owned(),
                false,
            )
            .into_any_element(),
            CollectionsStatus::Error(error) => {
                status_panel("Collections error", error.to_owned(), true).into_any_element()
            }
            CollectionsStatus::Empty => status_panel(
                "No collections yet",
                "Create a collection to group your library items.".to_owned(),
                false,
            )
            .into_any_element(),
            CollectionsStatus::NoItems => status_panel(
                "This collection is empty",
                "Select items in the library, then choose Add selected.".to_owned(),
                false,
            )
            .into_any_element(),
        }
    }

    fn items_grid(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        div()
            .id("collections-grid")
            .flex_1()
            .overflow_y_scroll()
            .p(px(14.0))
            .flex()
            .flex_wrap()
            .items_start()
            .gap(px(12.0))
            .children(
                self.item_ui
                    .visible_rows()
                    .iter()
                    .enumerate()
                    .map(|(index, row)| self.collection_card(index, row, cx)),
            )
    }

    fn collection_card(
        &self,
        index: usize,
        row: &BrowserRow,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let selected = self.item_ui.selected_keys().contains(&row.key);
        let current = self.item_ui.cursor() == Some(index);
        let poster = self.poster_for_row(row).cloned();
        let title = row.label.clone();
        let sublabel = row.sublabel.clone().unwrap_or_default();
        div()
            .id(ElementId::named_usize("collections-card", index))
            .w(px(132.0))
            .h(px(206.0))
            .rounded_md()
            .bg(if selected {
                rgb(0x243052)
            } else {
                rgb(0x1a1a20)
            })
            .border_1()
            .border_color(if selected {
                rgb(ACCENT)
            } else if current {
                rgb(0x515166)
            } else {
                rgb(BORDER)
            })
            .overflow_hidden()
            .flex()
            .flex_col()
            .cursor_pointer()
            .hover(|style| style.border_color(rgb(0x666680)))
            .child(if let Some(path) = poster {
                img(path)
                    .w_full()
                    .h(px(160.0))
                    .object_fit(ObjectFit::Cover)
                    .into_any_element()
            } else {
                div()
                    .w_full()
                    .h(px(160.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(rgb(0x24242b))
                    .text_color(rgb(0x6f6f7c))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title.chars().next().unwrap_or('?').to_string())
                    .into_any_element()
            })
            .child(
                div()
                    .h(px(46.0))
                    .p(px(7.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(9.5))
                            .text_color(rgb(MUTED))
                            .child(if row.watched {
                                "Watched".to_owned()
                            } else {
                                sublabel
                            }),
                    ),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.select_item(index);
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    if event.click_count >= 2 {
                        this.select_item(index);
                        this.play_selected();
                        cx.notify();
                    }
                }),
            )
    }

    fn items_list(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        div()
            .id("collections-list")
            .flex_1()
            .overflow_y_scroll()
            .p(px(6.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .children(
                self.item_ui
                    .visible_rows()
                    .iter()
                    .enumerate()
                    .map(|(index, row)| self.collection_row_item(index, row, cx)),
            )
    }

    fn collection_row_item(
        &self,
        index: usize,
        row: &BrowserRow,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let selected = self.item_ui.selected_keys().contains(&row.key);
        let current = self.item_ui.cursor() == Some(index);
        let poster = self.poster_for_row(row).cloned();
        let title = row.label.clone();
        let sublabel = row.sublabel.clone().unwrap_or_default();
        div()
            .id(ElementId::named_usize("collections-item", index))
            .h(px(46.0))
            .px(px(8.0))
            .rounded_md()
            .bg(if selected {
                rgb(0x243052)
            } else if current {
                rgb(0x202029)
            } else {
                rgb(SURFACE)
            })
            .border_1()
            .border_color(if selected { rgb(ACCENT) } else { rgb(SURFACE) })
            .flex()
            .items_center()
            .gap(px(10.0))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(0x24242b)))
            .child(if let Some(path) = poster {
                img(path)
                    .w(px(28.0))
                    .h(px(40.0))
                    .object_fit(ObjectFit::Cover)
                    .into_any_element()
            } else {
                div()
                    .w(px(28.0))
                    .h(px(40.0))
                    .rounded_sm()
                    .bg(rgb(0x2a2a32))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(rgb(MUTED))
                    .child(if row.watched { ICON_CHECK } else { "" })
                    .into_any_element()
            })
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(9.5))
                            .text_color(rgb(MUTED))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(if row.watched {
                                "Watched".to_owned()
                            } else {
                                sublabel
                            }),
                    ),
            )
            .child(
                div()
                    .text_size(px(9.5))
                    .text_color(rgb(MUTED))
                    .font_family(ICON_FONT)
                    .child(""),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.select_item(index);
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    if event.click_count >= 2 {
                        this.select_item(index);
                        this.play_selected();
                        cx.notify();
                    }
                }),
            )
    }

    fn footer(&self) -> gpui::Div {
        div()
            .h(px(30.0))
            .flex_shrink_0()
            .px(px(12.0))
            .border_t_1()
            .border_color(rgb(BORDER))
            .flex()
            .items_center()
            .gap(px(16.0))
            .text_size(px(9.5))
            .text_color(rgb(0x74747e))
            .child("Tab  Switch pane")
            .child("Arrows  Navigate")
            .child("Enter  Select / play")
            .child("F2  Rename")
            .child("Ctrl+N  New")
            .child("Esc  Close")
    }
}

/// Short human-readable description of a smart rule's constraints.
pub fn smart_rule_summary(rule: &SmartRule) -> String {
    let mut parts = Vec::new();
    let kind = match rule.kind {
        crate::library_collections::SmartKind::Any => "Any media",
        crate::library_collections::SmartKind::Movie => "Movies",
        crate::library_collections::SmartKind::Episode => "Episodes",
        crate::library_collections::SmartKind::Other => "Other media",
    };
    parts.push(kind.to_owned());
    match (rule.year_from, rule.year_to) {
        (Some(from), Some(to)) => parts.push(format!("{from}-{to}")),
        (Some(from), None) => parts.push(format!("from {from}")),
        (None, Some(to)) => parts.push(format!("until {to}")),
        (None, None) => {}
    }
    if !rule.genres.is_empty() {
        parts.push(format!("genres: {}", rule.genres.join(", ")));
    }
    if !rule.title_tokens.is_empty() {
        parts.push(format!("title: {}", rule.title_tokens.join(", ")));
    }
    if let Some(watched) = rule.watched {
        parts.push(if watched { "watched" } else { "unwatched" }.to_owned());
    }
    if let Some(after) = rule.added_after {
        parts.push(format!("added after {after}"));
    }
    if let Some(after) = rule.played_after {
        parts.push(format!("played after {after}"));
    }
    parts.join(" | ")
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

fn color_from_label(label: &str) -> u32 {
    let hex = label.trim().trim_start_matches('#');
    u32::from_str_radix(hex, 16)
        .ok()
        .filter(|_| hex.len() == 6)
        .unwrap_or(ACCENT)
}

fn section_label(text: &'static str) -> gpui::Div {
    div()
        .mt(px(6.0))
        .mb(px(4.0))
        .text_size(px(9.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(0x74747e))
        .child(text.to_ascii_uppercase())
}

fn status_panel(title: &'static str, body: String, error: bool) -> gpui::Div {
    div()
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
                .text_size(px(18.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if error { rgb(0xff9aa2) } else { rgb(TEXT) })
                .child(title),
        )
        .child(
            div()
                .max_w(px(420.0))
                .text_size(px(11.5))
                .text_color(rgb(MUTED))
                .child(body),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{LibraryItem, LocalMetadata, MediaKind};

    fn collection(id: u64, name: &str) -> Collection {
        Collection {
            id,
            name: name.to_owned(),
            description: String::new(),
            color: String::new(),
            tag: String::new(),
            items: Vec::new(),
            smart_rule: None,
        }
    }

    fn item(path: &str, title: &str) -> BrowserItem {
        BrowserItem::new(
            LibraryItem {
                path: PathBuf::from(path),
                kind: MediaKind::Movie,
                metadata: LocalMetadata {
                    title: Some(title.to_owned()),
                    year: Some(2016),
                    ..Default::default()
                },
                metadata_issue: None,
                sidecars: Default::default(),
            },
            false,
            None,
        )
    }

    fn view() -> CollectionsView {
        let mut view = CollectionsView::new();
        view.set_library_items(vec![
            item("a.mkv", "Arrival"),
            item("b.mkv", "Blade Runner"),
            item("c.mkv", "Contact"),
        ]);
        let mut favorites = collection(1, "Favorites");
        favorites.items = vec![PathBuf::from("a.mkv"), PathBuf::from("b.mkv")];
        view.set_collections(vec![favorites, collection(2, "Watchlist")]);
        view
    }

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    #[test]
    fn events_are_queued_in_order_and_drain_cleanly() {
        let mut view = view();
        view.select(1);
        assert!(view.create("New"));
        assert!(view.rename(1, "Top picks"));
        view.duplicate(1);
        view.delete(2);
        view.set_library_selection(vec![PathBuf::from("c.mkv"), PathBuf::from("a.mkv")]);
        assert!(view.add_selected());
        view.select_item(0);
        assert!(view.remove_selected());
        assert!(view.move_selected(false));
        assert!(view.play_selected());
        view.close();

        assert_eq!(
            view.events(),
            vec![
                CollectionsEvent::Select(1),
                CollectionsEvent::Create("New".to_owned()),
                CollectionsEvent::Rename {
                    id: 1,
                    name: "Top picks".to_owned(),
                },
                CollectionsEvent::Duplicate(1),
                CollectionsEvent::Delete(2),
                CollectionsEvent::AddItems {
                    collection: 1,
                    paths: vec![PathBuf::from("c.mkv")],
                },
                CollectionsEvent::RemoveItems {
                    collection: 1,
                    paths: vec![PathBuf::from("a.mkv")],
                },
                CollectionsEvent::Reorder {
                    collection: 1,
                    from: 0,
                    to: 1,
                },
                CollectionsEvent::Play(vec![PathBuf::from("a.mkv")]),
                CollectionsEvent::Close,
            ]
        );
        assert!(view.events().is_empty());
    }

    #[test]
    fn keyboard_navigation_switches_panes_and_selects() {
        let mut empty = CollectionsView::new();
        assert!(!empty.handle_key(&key("down")));
        assert!(!empty.handle_key(&key("enter")));
        assert!(empty.handle_key(&key("escape")));
        assert_eq!(empty.events(), vec![CollectionsEvent::Close]);

        let mut view = view();
        assert_eq!(view.cursor(), Some(0));
        assert!(view.handle_key(&key("down")));
        assert_eq!(view.cursor(), Some(1));
        assert!(view.handle_key(&key("home")));
        assert_eq!(view.cursor(), Some(0));
        assert!(view.handle_key(&key("end")));
        assert_eq!(view.cursor(), Some(1));
        assert!(view.handle_key(&key("enter")));
        assert_eq!(view.selected_collection(), Some(2));
        view.events();

        view.select(1);
        assert!(view.handle_key(&key("tab")));
        assert_eq!(view.focus(), Focus::Items);
        assert_eq!(view.item_cursor(), Some(0));
        assert!(view.handle_key(&key("down")));
        assert_eq!(view.item_cursor(), Some(1));
        assert!(view.handle_key(&key("tab")));
        assert_eq!(view.focus(), Focus::Collections);
    }

    #[test]
    fn rename_validation_rejects_bad_drafts_before_emitting() {
        let mut view = view();
        assert!(!view.rename(1, "   "));
        assert_eq!(view.error(), Some("collection name must not be empty"));
        assert!(!view.rename(1, "WATCHLIST"));
        assert!(view
            .error()
            .is_some_and(|error| error.contains("already exists")));
        assert!(!view.rename(1, &"x".repeat(MAX_NAME_LEN + 1)));
        assert!(!view.rename(1, "bad\nname"));
        assert!(!view.rename(99, "Other"));
        assert!(view.events().is_empty());

        assert!(view.rename(1, "Top picks"));
        assert_eq!(view.error(), None);
        assert_eq!(
            view.events(),
            vec![CollectionsEvent::Rename {
                id: 1,
                name: "Top picks".to_owned(),
            }]
        );
    }

    #[test]
    fn inline_name_editing_commits_and_cancels() {
        let mut view = view();
        view.select(1);
        assert_eq!(view.selected_collection(), Some(1));
        assert!(view.begin_rename());
        assert_eq!(view.name_draft(), Some("Favorites"));
        assert!(view.handle_key(&key("ctrl-a")));
        for character in "top picks".chars() {
            assert!(view.handle_key(&key(&character.to_string())));
        }
        assert_eq!(view.name_draft(), Some("top picks"));
        assert!(view.handle_key(&key("enter")));
        assert!(!view.is_editing());
        assert_eq!(
            view.events(),
            vec![
                CollectionsEvent::Select(1),
                CollectionsEvent::Rename {
                    id: 1,
                    name: "top picks".to_owned(),
                },
            ]
        );

        view.begin_create();
        for character in "New".chars() {
            assert!(view.handle_key(&key(&character.to_string())));
        }
        assert!(view.handle_key(&key("escape")));
        assert!(!view.is_editing());
        assert!(view.events().is_empty());

        view.begin_create();
        for character in "New".chars() {
            assert!(view.handle_key(&key(&character.to_string())));
        }
        assert!(view.handle_key(&key("enter")));
        assert_eq!(
            view.events(),
            vec![CollectionsEvent::Create("new".to_owned())]
        );
    }

    #[test]
    fn add_deduplicates_selection_and_remove_uses_row_selection() {
        let mut view = view();
        view.select(1);
        view.set_library_selection(vec![
            PathBuf::from("A.MKV"),
            PathBuf::from("c.mkv"),
            PathBuf::from("c.mkv"),
        ]);
        assert!(view.add_selected());
        assert_eq!(
            view.events().last(),
            Some(&CollectionsEvent::AddItems {
                collection: 1,
                paths: vec![PathBuf::from("c.mkv")],
            })
        );

        view.set_library_selection(Vec::new());
        assert!(!view.add_selected());
        view.select_item(1);
        assert!(view.remove_selected());
        assert_eq!(
            view.events().last(),
            Some(&CollectionsEvent::RemoveItems {
                collection: 1,
                paths: vec![PathBuf::from("b.mkv")],
            })
        );
    }

    #[test]
    fn reorder_moves_selected_item_within_bounds() {
        let mut view = view();
        view.select(1);
        view.select_item(1);
        assert!(view.move_selected(true));
        assert_eq!(
            view.events().last(),
            Some(&CollectionsEvent::Reorder {
                collection: 1,
                from: 1,
                to: 0,
            })
        );
        view.select_item(0);
        assert!(!view.move_selected(true));
        assert!(view.move_selected(false));
        assert_eq!(
            view.events().last(),
            Some(&CollectionsEvent::Reorder {
                collection: 1,
                from: 0,
                to: 1,
            })
        );
        view.set_collections(vec![collection(1, "Favorites")]);
        assert!(!view.move_selected(false));
    }

    #[test]
    fn empty_loading_error_and_ready_states_are_distinct() {
        let mut view = CollectionsView::new();
        assert_eq!(view.status(), CollectionsStatus::Empty);
        view.set_loading(true);
        assert_eq!(view.status(), CollectionsStatus::Loading);
        view.set_error(Some("store failed".to_owned()));
        assert_eq!(view.status(), CollectionsStatus::Error("store failed"));
        view.set_error(None);
        view.set_loading(false);

        view.set_collections(vec![collection(1, "Favorites")]);
        assert_eq!(view.status(), CollectionsStatus::NoItems);
        view.set_library_items(vec![item("a.mkv", "Arrival")]);
        view.set_collection_items(1, vec![PathBuf::from("a.mkv")]);
        assert_eq!(view.status(), CollectionsStatus::Ready);
        assert_eq!(view.visible_rows().len(), 1);
    }

    #[test]
    fn smart_collections_show_a_summary_and_disable_manual_edits() {
        let mut smart = collection(1, "Recent movies");
        smart.smart_rule = Some(crate::library_collections::SmartRule {
            kind: crate::library_collections::SmartKind::Movie,
            year_from: Some(2000),
            year_to: Some(2020),
            genres: vec!["Drama".to_owned()],
            title_tokens: vec!["arrival".to_owned()],
            watched: Some(false),
            added_after: Some(100),
            played_after: Some(200),
        });
        let summary = smart_rule_summary(smart.smart_rule.as_ref().unwrap());
        assert!(summary.contains("Movies"), "{summary}");
        assert!(summary.contains("2000-2020"), "{summary}");
        assert!(summary.contains("Drama"), "{summary}");
        assert!(summary.contains("unwatched"), "{summary}");

        let mut view = CollectionsView::new();
        view.set_collections(vec![smart]);
        view.select(1);
        view.set_library_selection(vec![PathBuf::from("a.mkv")]);
        assert!(!view.add_selected());
        assert!(!view.remove_selected());
        assert!(!view.move_selected(true));
        assert_eq!(view.events(), vec![CollectionsEvent::Select(1)]);
    }
}

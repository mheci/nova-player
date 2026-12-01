//! Host-driven GPUI SMB/UNC browser panel.
//!
//! The view owns presentation, navigation state, selection, address editing and
//! queued [`SmbBrowserEvent`]s. Directory reads happen in the host: it performs
//! the work and feeds results back with [`SmbBrowserView::entries_loaded`] or
//! [`SmbBrowserView::load_failed`]. No filesystem or network access, credential
//! store, playback or settings write happens here. Error text comes only from
//! the static messages in [`crate::smb_browser::BrowserError`], so an underlying
//! reader's message (which may quote credentials) is never surfaced.

use std::fmt;
use std::path::{Path, PathBuf};

use gpui::prelude::*;
use gpui::{
    div, px, relative, rgb, ClickEvent, Context, ElementId, FontWeight, Keystroke, Render, Window,
};

use crate::smb_browser::{self, BrowserError, Entry, EntryKind};
use crate::text_edit::{self, EditEvent, KeyEdit, TextEditState};

const SURFACE: u32 = 0x151518;
const BORDER: u32 = 0x2a2a32;
const TEXT: u32 = 0xe8e8ec;
const MUTED: u32 = 0x8b8b95;
const ACCENT: u32 = 0x7aa2ff;
const ERROR: u32 = 0xff9aa2;
const SELECTED: u32 = 0x232a3a;
const ICON_FONT: &str = "Segoe Fluent Icons";

const ICON_FOLDER: &str = "\u{e8b7}";
const ICON_MEDIA: &str = "\u{e714}";
const ICON_SUBTITLE: &str = "\u{e7c5}";
const ICON_OTHER: &str = "\u{e8a5}";
const ADDRESS_PLACEHOLDER: &str = r"\\server\share";

/// Actions the host must perform. All paths are normalized UNC paths and are
/// credential-free, so the derived `Debug` is safe for logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmbBrowserEvent {
    /// Open the selected media file.
    Open(PathBuf),
    /// Read and display this directory.
    EnterDirectory(PathBuf),
    GoUp,
    Back,
    Forward,
    Refresh,
    /// The user submitted a valid UNC address; the string is normalized.
    SetRoot(String),
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    List,
    Address,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavMode {
    New,
    Back,
    Forward,
    Refresh,
}

/// One in-flight navigation, kept so a failed read can restore the previous
/// location and history instead of leaving stale entries under a new address.
#[derive(Debug, Clone)]
struct PendingNav {
    path: PathBuf,
    previous: PathBuf,
    mode: NavMode,
}

/// State for one browsing session. All navigated paths stay at or below `root`.
pub struct SmbBrowserView {
    root: PathBuf,
    current: PathBuf,
    back: Vec<PathBuf>,
    forward: Vec<PathBuf>,
    entries: Vec<Entry>,
    cursor: Option<usize>,
    loading: bool,
    load_error: Option<BrowserError>,
    address: TextEditState,
    address_error: Option<BrowserError>,
    focus: Focus,
    pending: Option<PendingNav>,
    events: Vec<SmbBrowserEvent>,
}

impl Default for SmbBrowserView {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for SmbBrowserView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The raw address draft is deliberately omitted: it may contain a URL
        // with userinfo. `current` is a normalized/host-provided path only.
        f.debug_struct("SmbBrowserView")
            .field("current", &self.current)
            .field("entries", &self.entries.len())
            .field("cursor", &self.cursor)
            .field("loading", &self.loading)
            .field("error", &self.load_error)
            .finish_non_exhaustive()
    }
}

impl SmbBrowserView {
    pub fn new() -> Self {
        Self {
            root: PathBuf::new(),
            current: PathBuf::new(),
            back: Vec::new(),
            forward: Vec::new(),
            entries: Vec::new(),
            cursor: None,
            loading: false,
            load_error: None,
            address: TextEditState::with_limits(
                ADDRESS_PLACEHOLDER,
                text_edit::DEFAULT_MAX_BYTES,
                text_edit::DEFAULT_MAX_CHARS,
            ),
            address_error: None,
            focus: Focus::List,
            pending: None,
            events: Vec::new(),
        }
    }

    // -- Queries --

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn current(&self) -> &Path {
        &self.current
    }

    /// Root-to-current path list, including both ends.
    pub fn breadcrumb(&self) -> Vec<PathBuf> {
        let mut parts = vec![self.current.clone()];
        let mut last = self.current.clone();
        while last != self.root {
            match last.parent() {
                Some(parent) if parent != last => {
                    last = parent.to_path_buf();
                    parts.push(last.clone());
                }
                _ => break,
            }
        }
        parts.reverse();
        parts
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }

    pub fn selected(&self) -> Option<&Entry> {
        self.cursor.and_then(|index| self.entries.get(index))
    }

    pub fn loading(&self) -> bool {
        self.loading
    }

    pub fn error(&self) -> Option<&BrowserError> {
        self.load_error.as_ref()
    }

    /// Static, credential-free message for either an address or a load error.
    pub fn error_text(&self) -> Option<String> {
        self.address_error
            .as_ref()
            .or(self.load_error.as_ref())
            .map(|error| error.to_string())
    }

    pub fn status_text(&self) -> String {
        if self.loading {
            return "Reading folder…".to_owned();
        }
        if self.error_text().is_some() {
            return "Cannot browse this location".to_owned();
        }
        format!("{} items", self.entries.len())
    }

    pub fn address_text(&self) -> &str {
        self.address.text()
    }

    /// True when the current address draft parses as a UNC/SMB source.
    pub fn address_valid(&self) -> bool {
        smb_browser::normalize_share(Path::new(self.address.text())).is_ok()
    }

    pub fn address_error(&self) -> Option<&BrowserError> {
        self.address_error.as_ref()
    }

    pub fn is_address_focused(&self) -> bool {
        self.focus == Focus::Address
    }

    /// Display text and the caret offsets used by the address field.
    pub fn address_display(&self) -> (String, String) {
        let text = self.address.text();
        if text.is_empty() {
            return (ADDRESS_PLACEHOLDER.to_owned(), String::new());
        }
        let caret = self.address.cursor().min(text.len());
        // Cursor positions are grapheme boundaries, so slicing here is safe.
        (text[..caret].to_owned(), text[caret..].to_owned())
    }

    pub fn can_go_up(&self) -> bool {
        self.current != self.root && self.current.parent().is_some()
    }

    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    pub fn events(&mut self) -> Vec<SmbBrowserEvent> {
        std::mem::take(&mut self.events)
    }

    // -- Host feeds. Results are accepted only for the current location. --

    /// Seed or reset the browser at a host-provided root and its first listing.
    pub fn set_location(&mut self, root: PathBuf, entries: Vec<Entry>) {
        self.root = root.clone();
        self.current = root.clone();
        self.back.clear();
        self.forward.clear();
        self.entries = entries;
        self.cursor = (!self.entries.is_empty()).then_some(0);
        self.loading = false;
        self.load_error = None;
        self.address_error = None;
        self.address.set_text(&root.to_string_lossy());
        self.focus = Focus::List;
        self.pending = None;
    }

    pub fn set_address_text(&mut self, text: &str) {
        self.address.set_text(text);
        self.address_error = None;
    }

    /// Accept a successful directory read. Stale paths are ignored.
    pub fn entries_loaded(&mut self, path: PathBuf, entries: Vec<Entry>) -> bool {
        if path != self.current {
            return false;
        }
        if let Some(pending) = self.pending.take() {
            match pending.mode {
                NavMode::New => {
                    self.back.push(pending.previous);
                    self.forward.clear();
                }
                NavMode::Back => self.forward.push(pending.previous),
                NavMode::Forward => self.back.push(pending.previous),
                NavMode::Refresh => {}
            }
        }
        self.entries = entries;
        self.cursor = (!self.entries.is_empty()).then_some(0);
        self.loading = false;
        self.load_error = None;
        true
    }

    /// Record a failed directory read. The previous location and history are
    /// restored so a failed navigation is never silently committed.
    pub fn load_failed(&mut self, path: PathBuf, error: BrowserError) -> bool {
        if path != self.current {
            return false;
        }
        if let Some(pending) = self.pending.take() {
            match pending.mode {
                NavMode::Back => self.back.push(pending.path),
                NavMode::Forward => self.forward.push(pending.path),
                NavMode::New | NavMode::Refresh => {}
            }
            self.current = pending.previous;
        }
        self.loading = false;
        self.load_error = Some(error);
        true
    }

    // -- Navigation. Each action emits one event for the host. --

    fn begin_nav(&mut self, path: PathBuf, mode: NavMode) {
        self.pending = Some(PendingNav {
            path: path.clone(),
            previous: self.current.clone(),
            mode,
        });
        self.current = path;
        self.loading = true;
        self.load_error = None;
        self.address_error = None;
    }

    /// Enter a listed directory. Paths outside the share root are ignored.
    pub fn enter_directory(&mut self, path: PathBuf) -> bool {
        if path == self.current || !path.starts_with(&self.root) {
            return false;
        }
        self.begin_nav(path.clone(), NavMode::New);
        self.events.push(SmbBrowserEvent::EnterDirectory(path));
        true
    }

    pub fn go_up(&mut self) -> bool {
        let Some(parent) = (self.current != self.root)
            .then(|| self.current.parent().map(Path::to_path_buf))
            .flatten()
        else {
            return false;
        };
        self.begin_nav(parent, NavMode::New);
        self.events.push(SmbBrowserEvent::GoUp);
        true
    }

    pub fn back(&mut self) -> bool {
        let Some(target) = self.back.pop() else {
            return false;
        };
        self.begin_nav(target, NavMode::Back);
        self.events.push(SmbBrowserEvent::Back);
        true
    }

    pub fn forward(&mut self) -> bool {
        let Some(target) = self.forward.pop() else {
            return false;
        };
        self.begin_nav(target, NavMode::Forward);
        self.events.push(SmbBrowserEvent::Forward);
        true
    }

    pub fn refresh(&mut self) -> bool {
        self.begin_nav(self.current.clone(), NavMode::Refresh);
        self.events.push(SmbBrowserEvent::Refresh);
        true
    }

    /// Validate and submit the address draft. Invalid text stays in the field
    /// with a safe validation error and emits no event.
    pub fn submit_address(&mut self) -> bool {
        let text = self.address.text().to_owned();
        match smb_browser::normalize_share(Path::new(&text)) {
            Ok(path) => {
                let shown = path.to_string_lossy().into_owned();
                self.address.set_text(&shown);
                self.address_error = None;
                self.root = path.clone();
                self.current = path;
                self.back.clear();
                self.forward.clear();
                self.entries.clear();
                self.cursor = None;
                self.loading = true;
                self.load_error = None;
                self.pending = None;
                self.focus = Focus::List;
                self.events.push(SmbBrowserEvent::SetRoot(shown));
                true
            }
            Err(error) => {
                self.address_error = Some(error);
                true
            }
        }
    }

    pub fn cancel(&mut self) -> bool {
        self.address.cancel();
        self.focus = Focus::List;
        self.events.push(SmbBrowserEvent::Cancel);
        true
    }

    // -- Selection and activation --

    pub fn select(&mut self, index: usize) {
        if index < self.entries.len() {
            self.cursor = Some(index);
        }
    }

    fn move_selection(&mut self, delta: isize) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        let current = self.cursor.unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, self.entries.len() as isize - 1) as usize;
        self.select(next);
        true
    }

    /// Activate the selected entry: directories navigate, files open as media.
    pub fn activate_selected(&mut self) -> bool {
        let Some(entry) = self.selected().cloned() else {
            return false;
        };
        match entry.kind {
            EntryKind::Directory => self.enter_directory(entry.path),
            _ => {
                self.events.push(SmbBrowserEvent::Open(entry.path));
                true
            }
        }
    }

    // -- Keyboard --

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
            self.focus = match self.focus {
                Focus::List => Focus::Address,
                Focus::Address => Focus::List,
            };
            return true;
        }
        if self.focus == Focus::Address {
            let edit = text_edit::key_edit(&edit_key(keystroke), ctrl, shift);
            if edit == KeyEdit::None
                || matches!(edit, KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste)
            {
                return false;
            }
            self.address.apply(edit, "");
            if matches!(self.address.take_event(), Some(EditEvent::Submitted(_))) {
                return self.submit_address();
            }
            self.address_error = None;
            return true;
        }
        match key {
            "up" => self.move_selection(-1),
            "down" => self.move_selection(1),
            "home" => {
                if self.entries.is_empty() {
                    return false;
                }
                self.select(0);
                true
            }
            "end" => {
                if self.entries.is_empty() {
                    return false;
                }
                self.select(self.entries.len() - 1);
                true
            }
            "enter" | "return" => self.activate_selected(),
            "backspace" => self.go_up(),
            _ => false,
        }
    }
}

impl Render for SmbBrowserView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .occlude()
            .w(px(640.0))
            .max_h(relative(0.86))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_lg()
            .shadow_lg()
            .flex()
            .flex_col()
            .font_family("Segoe UI")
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
                            .child("Browse network share"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(div().text_size(px(10.5)).text_color(rgb(MUTED)).child(
                                "↑↓ select · Enter open · Backspace up · Tab address · Esc close",
                            ))
                            .child(
                                div()
                                    .id("smb-close")
                                    .px(px(10.0))
                                    .py(px(5.0))
                                    .rounded_md()
                                    .bg(rgb(0x24242b))
                                    .text_size(px(10.5))
                                    .cursor_pointer()
                                    .hover(|style| style.bg(rgb(0x2d2d37)))
                                    .child("Close")
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.cancel();
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(self.toolbar(cx))
            .child(self.breadcrumb_row())
            .child(
                div()
                    .id("smb-browser-body")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .px(px(12.0))
                    .py(px(10.0))
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(self.body(cx)),
            )
            .child(
                div()
                    .px(px(18.0))
                    .py(px(10.0))
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .text_size(px(10.5))
                    .text_color(rgb(MUTED))
                    .child(self.status_text()),
            )
    }
}

impl SmbBrowserView {
    fn toolbar(&self, cx: &mut Context<Self>) -> gpui::Div {
        let row = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .px(px(18.0))
            .py(px(10.0))
            .border_b_1()
            .border_color(rgb(BORDER));
        let row = self.nav_button(
            row,
            "smb-back",
            "◀",
            self.can_go_back(),
            cx,
            |this, cx| {
                this.back();
                cx.notify();
            },
        );
        let row = self.nav_button(
            row,
            "smb-forward",
            "▶",
            self.can_go_forward(),
            cx,
            |this, cx| {
                this.forward();
                cx.notify();
            },
        );
        let row = self.nav_button(row, "smb-up", "▲", self.can_go_up(), cx, |this, cx| {
            this.go_up();
            cx.notify();
        });
        let row = self.nav_button(row, "smb-refresh", "↻", true, cx, |this, cx| {
            this.refresh();
            cx.notify();
        });

        let (before, after) = self.address_display();
        let focused = self.is_address_focused();
        row.child(
            div()
                .id("smb-address")
                .flex_1()
                .h(px(34.0))
                .px(px(10.0))
                .rounded_md()
                .bg(rgb(0x1a1a20))
                .border_1()
                .border_color(if focused { rgb(ACCENT) } else { rgb(BORDER) })
                .flex()
                .items_center()
                .cursor_text()
                .text_size(px(12.0))
                .text_color(if self.address_text().is_empty() {
                    rgb(MUTED)
                } else {
                    rgb(TEXT)
                })
                .child(before)
                .when(focused, |this| {
                    this.child(div().w(px(1.0)).h(px(14.0)).bg(rgb(ACCENT)))
                })
                .child(after)
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.focus = Focus::Address;
                    cx.notify();
                })),
        )
    }

    fn nav_button(
        &self,
        row: gpui::Div,
        id: &'static str,
        glyph: &'static str,
        enabled: bool,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> gpui::Div {
        row.child(
            div()
                .id(ElementId::Name(id.into()))
                .w(px(30.0))
                .h(px(30.0))
                .rounded_md()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgb(if enabled { 0x1d1d24 } else { 0x151518 }))
                .text_color(rgb(if enabled { TEXT } else { MUTED }))
                .text_size(px(12.0))
                .when(enabled, |this| {
                    this.cursor_pointer().hover(|s| s.bg(rgb(0x292931)))
                })
                .child(glyph)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| action(this, cx))),
        )
    }

    fn breadcrumb_row(&self) -> gpui::Div {
        let mut row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(4.0))
            .px(px(18.0))
            .py(px(8.0))
            .text_size(px(10.5))
            .text_color(rgb(MUTED));
        let crumbs = self.breadcrumb();
        for (index, path) in crumbs.iter().enumerate() {
            if index > 0 {
                row = row.child(div().text_color(rgb(0x55555e)).child("›"));
            }
            row = row.child(
                div()
                    .id(ElementId::named_usize("smb-crumb", index))
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded_sm()
                    .text_color(rgb(if index + 1 == crumbs.len() {
                        TEXT
                    } else {
                        0xa9a9b3
                    }))
                    .child(path.file_name().map_or_else(
                        || path.to_string_lossy().into_owned(),
                        |name| name.to_string_lossy().into_owned(),
                    )),
            );
        }
        row
    }

    fn body(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        if let Some(error) = self.error_text() {
            return div()
                .id("smb-error")
                .flex()
                .flex_col()
                .gap(px(6.0))
                .text_size(px(12.0))
                .text_color(rgb(ERROR))
                .child("This location cannot be browsed")
                .child(div().text_size(px(11.0)).child(error))
                .into_any_element();
        }
        if self.loading {
            return div()
                .id("smb-loading")
                .text_size(px(12.0))
                .text_color(rgb(MUTED))
                .child("Reading folder…")
                .into_any_element();
        }
        if self.entries.is_empty() {
            return div()
                .id("smb-empty")
                .text_size(px(12.0))
                .text_color(rgb(MUTED))
                .child("This folder is empty.")
                .into_any_element();
        }

        let selected = self.cursor();
        let mut list = div().id("smb-entries").flex().flex_col().gap(px(2.0));
        for (index, entry) in self.entries.iter().enumerate() {
            let active = selected == Some(index);
            let icon = entry_icon(entry.kind);
            let name = entry.name.to_string_lossy().into_owned();
            list = list.child(
                div()
                    .id(ElementId::named_usize("smb-entry", index))
                    .h(px(30.0))
                    .px(px(10.0))
                    .rounded_md()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .text_size(px(11.5))
                    .bg(if active { rgb(SELECTED) } else { rgb(SURFACE) })
                    .text_color(if active { rgb(TEXT) } else { rgb(0xc0c0c8) })
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(0x222229)))
                    .child(
                        div()
                            .w(px(18.0))
                            .font_family(ICON_FONT)
                            .text_size(px(13.0))
                            .text_color(rgb(ACCENT))
                            .child(icon),
                    )
                    .child(div().flex_1().overflow_hidden().text_ellipsis().child(name))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.select(index);
                        cx.notify();
                    })),
            );
        }
        list.into_any_element()
    }
}

fn entry_icon(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Directory => ICON_FOLDER,
        EntryKind::Media => ICON_MEDIA,
        EntryKind::Subtitle => ICON_SUBTITLE,
        EntryKind::Other => ICON_OTHER,
    }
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

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn root() -> PathBuf {
        PathBuf::from(r"C:\share")
    }

    fn entry_in(root: &Path, name: &str, kind: EntryKind) -> Entry {
        Entry {
            name: name.into(),
            path: root.join(name),
            kind,
        }
    }

    fn entry(name: &str, kind: EntryKind) -> Entry {
        entry_in(&root(), name, kind)
    }

    fn seeded() -> SmbBrowserView {
        let mut view = SmbBrowserView::new();
        view.set_location(
            root(),
            vec![
                entry("Movies", EntryKind::Directory),
                entry("film.mkv", EntryKind::Media),
                entry("film.srt", EntryKind::Subtitle),
                entry("notes.txt", EntryKind::Other),
            ],
        );
        view
    }

    #[test]
    fn open_and_directory_events_come_from_the_selected_entry() {
        let mut view = seeded();
        assert_eq!(view.selected().unwrap().name, "Movies");
        assert!(view.activate_selected());
        assert_eq!(
            view.events(),
            vec![SmbBrowserEvent::EnterDirectory(root().join("Movies"))]
        );

        // Every file kind opens as media; directories navigate instead.
        view.select(1);
        assert!(view.activate_selected());
        view.select(2);
        assert!(view.activate_selected());
        view.select(3);
        assert!(view.activate_selected());
        assert_eq!(
            view.events(),
            vec![
                SmbBrowserEvent::Open(root().join("film.mkv")),
                SmbBrowserEvent::Open(root().join("film.srt")),
                SmbBrowserEvent::Open(root().join("notes.txt")),
            ]
        );
    }

    #[test]
    fn navigation_events_and_history_are_emitted() {
        let mut view = seeded();
        view.select(0);
        assert!(view.activate_selected());
        view.entries_loaded(
            root().join("Movies"),
            vec![entry_in(
                &root().join("Movies"),
                "in-folder.mp4",
                EntryKind::Media,
            )],
        );
        assert_eq!(view.current(), root().join("Movies"));
        assert!(view.can_go_back());

        assert!(view.back());
        view.entries_loaded(root(), vec![]);
        assert!(view.can_go_forward());
        assert!(view.forward());
        view.entries_loaded(root().join("Movies"), vec![]);

        assert!(view.refresh());
        assert!(view.go_up());
        assert!(!view.go_up()); // clamped at the share root
        assert!(view.cancel());

        assert_eq!(
            view.events(),
            vec![
                SmbBrowserEvent::EnterDirectory(root().join("Movies")),
                SmbBrowserEvent::Back,
                SmbBrowserEvent::Forward,
                SmbBrowserEvent::Refresh,
                SmbBrowserEvent::GoUp,
                SmbBrowserEvent::Cancel,
            ]
        );
    }

    #[test]
    fn failed_navigation_restores_location_and_history() {
        let mut view = seeded();
        view.select(0);
        assert!(view.activate_selected());
        assert!(view.load_failed(root().join("Movies"), BrowserError::AccessDenied));
        assert_eq!(view.current(), root());
        assert!(!view.can_go_back());
        assert_eq!(view.error(), Some(&BrowserError::AccessDenied));
        assert!(!view.loading());

        // A failed navigation is not recorded in history.
        assert!(!view.back());
        assert!(!view.events().contains(&SmbBrowserEvent::Back));
    }

    #[test]
    fn selection_keys_and_activation() {
        let mut view = seeded();
        assert_eq!(view.cursor(), Some(0));
        assert!(view.handle_key(&key("down")));
        assert_eq!(view.selected().unwrap().name, "film.mkv");
        assert!(view.handle_key(&key("end")));
        assert_eq!(view.selected().unwrap().name, "notes.txt");
        assert!(view.handle_key(&key("home")));
        assert_eq!(view.selected().unwrap().name, "Movies");
        assert!(view.handle_key(&key("up"))); // clamped at the top
        assert_eq!(view.cursor(), Some(0));
        assert!(view.handle_key(&key("enter")));
        assert_eq!(
            view.events(),
            vec![SmbBrowserEvent::EnterDirectory(root().join("Movies"))]
        );
        assert!(!view.handle_key(&key("f5")));
    }

    #[test]
    fn address_validation_and_set_root_event() {
        let mut view = seeded();
        view.set_address_text("not a share");
        assert!(!view.address_valid());
        assert!(view.handle_key(&key("tab")));
        assert!(view.is_address_focused());
        assert!(view.handle_key(&key("enter")));
        assert_eq!(view.address_error(), Some(&BrowserError::InvalidSource));
        assert!(view.events().is_empty());

        view.set_address_text("smb://alice:top-secret@server/share/Movies");
        assert!(view.address_valid());
        assert!(view.handle_key(&key("enter")));
        assert_eq!(
            view.events(),
            vec![SmbBrowserEvent::SetRoot(
                r"\\server\share\Movies".to_owned()
            )]
        );
        assert!(!view.address_text().contains("alice"));
        assert!(!view.address_text().contains("top-secret"));
        assert_eq!(view.current(), Path::new(r"\\server\share\Movies"));
        assert!(view.loading());
        assert!(view.address_error().is_none());
    }

    #[test]
    fn error_and_empty_display_are_credential_free() {
        let mut view = seeded();
        view.set_location(PathBuf::from(r"C:\empty"), vec![]);
        assert!(view.entries().is_empty());
        assert_eq!(view.cursor(), None);
        assert!(view.error_text().is_none());
        assert!(view.status_text().contains("0 items"));

        assert!(view.load_failed(PathBuf::from(r"C:\empty"), BrowserError::AccessDenied));
        let shown = view.error_text().unwrap();
        assert!(shown.contains("denied"));
        assert!(!shown.contains("alice"));
        assert!(!shown.contains("password"));
        assert!(!shown.contains(r"C:\empty"));
        assert!(view.status_text().contains("Cannot browse"));

        assert!(view.entries_loaded(
            PathBuf::from(r"C:\empty"),
            vec![entry_in(Path::new(r"C:\empty"), "ok.mp4", EntryKind::Media)]
        ));
        assert!(view.error_text().is_none());
        assert_eq!(view.cursor(), Some(0));

        let offline = BrowserError::Offline.to_string();
        assert!(offline.contains("unavailable"));
        assert!(!offline.contains("alice"));
    }

    #[test]
    fn stale_results_are_ignored() {
        let mut view = seeded();
        view.select(0);
        assert!(view.activate_selected());
        assert!(!view.entries_loaded(
            PathBuf::from(r"C:\other"),
            vec![entry("wrong.mp4", EntryKind::Media)]
        ));
        assert!(!view.load_failed(PathBuf::from(r"C:\other"), BrowserError::Offline));
        assert!(view.loading());
        assert!(view.error().is_none());

        assert!(view.entries_loaded(root().join("Movies"), vec![]));
        assert!(!view.loading());
        assert_eq!(view.entries().len(), 0);
    }
}

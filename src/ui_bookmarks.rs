//! Host-driven GPUI bookmarks panel.
//!
//! The view owns presentation, selection and inline rename only. The host owns
//! the [`BookmarkStore`], playback position and all I/O: it feeds a snapshot
//! with [`BookmarksView::set_state`] and drains queued [`BookmarksEvent`]s with
//! [`BookmarksView::events`]. Nothing here reads the clock, a file or a
//! database.

use crate::bookmarks::{
    self, Bookmark, BookmarkStore, Chapter, MediaKey, DEDUPE_WINDOW_SECS, MAX_BOOKMARKS_PER_MEDIA,
    MAX_LABEL_BYTES,
};
use crate::text_edit::{self, KeyEdit, TextEditState};
use gpui::prelude::*;
use gpui::{div, px, rgb, ClickEvent, Context, ElementId, FontWeight, Keystroke, Render, Window};

const SURFACE: u32 = 0x151518;
const BORDER: u32 = 0x2a2a32;
const TEXT: u32 = 0xe8e8ec;
const MUTED: u32 = 0x8b8b95;
const ACCENT: u32 = 0x7aa2ff;
const ERROR: u32 = 0xff9aa2;

/// Requests the host fulfils against its own bookmark store and playback.
#[derive(Debug, Clone, PartialEq)]
pub enum BookmarksEvent {
    /// Seek to this position in the current media.
    Seek(f64),
    /// Add a bookmark at the host's current playback position.
    Add {
        label: String,
    },
    Rename {
        id: u64,
        label: String,
    },
    Delete(u64),
    Close,
    Export,
    Import,
}

/// Presentation of one bookmark, in the order the panel shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct BookmarkRow {
    pub id: u64,
    pub position_secs: f64,
    pub time: String,
    pub chapter: String,
    pub label: String,
    pub created: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelAction {
    Add,
    Rename,
    Delete,
    Export,
    Import,
    Close,
}

pub struct BookmarksView {
    media: Option<MediaKey>,
    rows: Vec<BookmarkRow>,
    chapters: Vec<Chapter>,
    position_secs: f64,
    duration_secs: f64,
    selected_id: Option<u64>,
    draft: Option<TextEditState>,
    error: Option<String>,
    events: Vec<BookmarksEvent>,
}

impl Default for BookmarksView {
    fn default() -> Self {
        Self::new()
    }
}

impl BookmarksView {
    pub fn new() -> Self {
        Self {
            media: None,
            rows: Vec::new(),
            chapters: Vec::new(),
            position_secs: 0.0,
            duration_secs: 0.0,
            selected_id: None,
            draft: None,
            error: None,
            events: Vec::new(),
        }
    }

    /// Replace the panel's snapshot. Bookmarks come from the host's store for
    /// `media` and are displayed in position order; `duration_secs <= 0` means
    /// unknown. Selection is preserved by bookmark id across refreshes.
    pub fn set_state(
        &mut self,
        media: Option<&MediaKey>,
        store: &BookmarkStore,
        position_secs: f64,
        duration_secs: f64,
        chapters: Vec<Chapter>,
    ) {
        self.media = media.cloned();
        self.position_secs = position_secs;
        self.duration_secs = duration_secs;
        self.chapters = chapters;
        let mut rows: Vec<_> = media
            .map(|media| store.list(media))
            .unwrap_or_default()
            .iter()
            .map(|bookmark| self.row_for(bookmark))
            .collect();
        rows.sort_by(|a, b| {
            a.position_secs
                .total_cmp(&b.position_secs)
                .then_with(|| a.id.cmp(&b.id))
        });
        if self
            .selected_id
            .is_some_and(|id| !rows.iter().any(|row| row.id == id))
        {
            self.selected_id = None;
            self.draft = None;
        }
        self.rows = rows;
    }

    pub fn rows(&self) -> &[BookmarkRow] {
        &self.rows
    }

    pub fn selected(&self) -> Option<&BookmarkRow> {
        let id = self.selected_id?;
        self.rows.iter().find(|row| row.id == id)
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn is_renaming(&self) -> bool {
        self.draft.is_some()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn current_position_secs(&self) -> f64 {
        self.position_secs
    }

    /// Select by bookmark id; used by the host to restore a selection.
    pub fn select(&mut self, id: u64) -> bool {
        if !self.rows.iter().any(|row| row.id == id) {
            return false;
        }
        self.selected_id = Some(id);
        true
    }

    /// Drain queued host requests in generation order.
    pub fn events(&mut self) -> Vec<BookmarksEvent> {
        std::mem::take(&mut self.events)
    }

    fn row_for(&self, bookmark: &Bookmark) -> BookmarkRow {
        let chapter = bookmark
            .chapter
            .clone()
            .or_else(|| bookmarks::chapter_at(bookmark.position_seconds, &self.chapters));
        BookmarkRow {
            id: bookmark.id,
            position_secs: bookmark.position_seconds,
            time: format_time(bookmark.position_seconds),
            chapter: chapter.map_or_else(String::new, |chapter| {
                format!("Ch {} · {}", chapter.index, chapter.title)
            }),
            label: bookmark.label.clone(),
            created: format_date(bookmark.created_at),
        }
    }

    fn selected_index(&self) -> Option<usize> {
        let id = self.selected_id?;
        self.rows.iter().position(|row| row.id == id)
    }

    fn move_selection(&mut self, delta: isize) -> bool {
        if self.rows.is_empty() {
            return false;
        }
        let index = match self.selected_index() {
            Some(index) => (index as isize + delta).clamp(0, self.rows.len() as isize - 1) as usize,
            None if delta > 0 => 0,
            None => self.rows.len() - 1,
        };
        self.selected_id = Some(self.rows[index].id);
        true
    }

    fn select_row(&mut self, index: usize) {
        if self.draft.is_some() && !self.commit_rename() {
            // An invalid draft must not trap navigation; the message stays visible.
            self.draft = None;
        }
        self.selected_id = self.rows.get(index).map(|row| row.id);
    }

    fn add(&mut self) {
        match self.validated_add_label() {
            Ok(label) => {
                self.events.push(BookmarksEvent::Add { label });
                self.error = None;
            }
            Err(error) => self.error = Some(error.into()),
        }
    }

    fn validated_add_label(&self) -> Result<String, &'static str> {
        if self.media.is_none() {
            return Err("No media is loaded.");
        }
        let position = self.position_secs;
        if !position.is_finite() || position < 0.0 {
            return Err("Playback position is unavailable.");
        }
        if self.duration_secs.is_finite()
            && self.duration_secs > 0.0
            && position > self.duration_secs
        {
            return Err("Position is beyond the media duration.");
        }
        if self.rows.len() >= MAX_BOOKMARKS_PER_MEDIA {
            return Err("Bookmark limit reached for this media.");
        }
        if self
            .rows
            .iter()
            .any(|row| (row.position_secs - position).abs() <= DEDUPE_WINDOW_SECS)
        {
            return Err("A bookmark already exists near this position.");
        }
        Ok(match bookmarks::chapter_at(position, &self.chapters) {
            Some(chapter) => format!("Chapter {}", chapter.index),
            None => format_time(position),
        })
    }

    fn begin_rename(&mut self) -> bool {
        let Some(label) = self.selected().map(|row| row.label.clone()) else {
            return false;
        };
        let mut draft =
            TextEditState::with_limits("Bookmark label", MAX_LABEL_BYTES, MAX_LABEL_BYTES);
        draft.set_text(&label);
        self.draft = Some(draft);
        self.error = None;
        true
    }

    fn cancel_rename(&mut self) {
        self.draft = None;
        self.error = None;
    }

    fn commit_rename(&mut self) -> bool {
        let Some(draft) = self.draft.as_ref() else {
            return false;
        };
        let text = draft.text();
        match validate_label(text) {
            Ok(label) => {
                if let Some(id) = self.selected_id {
                    self.events.push(BookmarksEvent::Rename { id, label });
                }
                self.draft = None;
                self.error = None;
                true
            }
            Err(error) => {
                self.error = Some(error.into());
                false
            }
        }
    }

    fn seek_selected(&mut self) -> bool {
        let Some(position) = self.selected().map(|row| row.position_secs) else {
            return false;
        };
        self.events.push(BookmarksEvent::Seek(position));
        true
    }

    fn delete_selected(&mut self) -> bool {
        let Some(id) = self.selected_id else {
            return false;
        };
        self.events.push(BookmarksEvent::Delete(id));
        self.selected_id = None;
        self.draft = None;
        true
    }

    fn activate(&mut self, action: PanelAction) {
        match action {
            PanelAction::Add => self.add(),
            PanelAction::Rename => {
                self.begin_rename();
            }
            PanelAction::Delete => {
                self.delete_selected();
            }
            PanelAction::Export => self.events.push(BookmarksEvent::Export),
            PanelAction::Import => self.events.push(BookmarksEvent::Import),
            PanelAction::Close => self.events.push(BookmarksEvent::Close),
        }
    }

    /// Consume a key while an inline rename is open. Clipboard edits belong to
    /// the host, so copy/cut/paste are left unhandled.
    fn handle_rename_key(&mut self, keystroke: &Keystroke) -> bool {
        let key = keystroke.key.as_str();
        match key {
            "enter" | "return" => {
                self.commit_rename();
                true
            }
            "escape" | "esc" => {
                self.cancel_rename();
                true
            }
            _ => {
                let edit = text_edit::key_edit(
                    &edit_key(keystroke),
                    keystroke.modifiers.control,
                    keystroke.modifiers.shift,
                );
                if matches!(
                    edit,
                    KeyEdit::None | KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste
                ) {
                    return false;
                }
                if let Some(draft) = self.draft.as_mut() {
                    draft.apply(edit, "");
                    self.error = None;
                }
                true
            }
        }
    }

    /// Returns true when the panel consumed the key.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        if self.draft.is_some() {
            return self.handle_rename_key(keystroke);
        }
        let key = keystroke.key.as_str();
        match key {
            "up" => self.move_selection(-1),
            "down" => self.move_selection(1),
            "enter" | "return" => self.seek_selected(),
            "delete" => self.delete_selected(),
            "f2" => self.begin_rename(),
            "escape" | "esc" => {
                self.events.push(BookmarksEvent::Close);
                true
            }
            _ => false,
        }
    }
}

/// Mirror of the store's label rule, for inline feedback before an event is
/// emitted. The host revalidates when it applies the change.
fn validate_label(raw: &str) -> Result<String, &'static str> {
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return Err("Label cannot be empty.");
    }
    if cleaned.len() > MAX_LABEL_BYTES {
        return Err("Label is too long.");
    }
    Ok(cleaned.to_owned())
}

/// `M:SS` below an hour, `H:MM:SS` from an hour up.
pub fn format_time(seconds: f64) -> String {
    let total = if seconds.is_finite() {
        seconds.max(0.0) as u64
    } else {
        0
    };
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

/// UTC `YYYY-MM-DD` for a Unix-seconds timestamp, without a clock or a date
/// dependency. Negative timestamps are supported via Euclidean division.
pub fn format_date(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = year + i64::from(month <= 2);
    format!("{year:04}-{:02}-{:02}", month, day)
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

impl Render for BookmarksView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x0b0b0c))
            .text_color(rgb(TEXT))
            .font_family("Segoe UI")
            .child(self.header(cx))
            .when(self.error.is_some(), |this| this.child(self.error_bar()))
            .child(if self.rows.is_empty() {
                self.empty_state(cx).into_any_element()
            } else {
                self.list(cx).into_any_element()
            })
            .child(self.footer())
    }
}

impl BookmarksView {
    fn header(&self, cx: &mut Context<Self>) -> gpui::Div {
        div()
            .h(px(44.0))
            .flex_shrink_0()
            .px(px(12.0))
            .border_b_1()
            .border_color(rgb(BORDER))
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Bookmarks"),
            )
            .child(
                div()
                    .mr(px(6.0))
                    .text_size(px(10.0))
                    .text_color(rgb(MUTED))
                    .child(format!("{} saved", self.rows.len())),
            )
            .child(self.button("bookmarks-add", "Add", PanelAction::Add, true, cx))
            .child(self.button(
                "bookmarks-rename",
                "Rename",
                PanelAction::Rename,
                self.selected().is_some(),
                cx,
            ))
            .child(self.button(
                "bookmarks-delete",
                "Delete",
                PanelAction::Delete,
                self.selected().is_some() && self.draft.is_none(),
                cx,
            ))
            .child(div().flex_1())
            .child(self.button("bookmarks-export", "Export", PanelAction::Export, true, cx))
            .child(self.button("bookmarks-import", "Import", PanelAction::Import, true, cx))
            .child(self.button("bookmarks-close", "Close", PanelAction::Close, true, cx))
    }

    fn button(
        &self,
        id: &'static str,
        label: &'static str,
        action: PanelAction,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let mut button = div()
            .id(id)
            .h(px(26.0))
            .px(px(9.0))
            .rounded_md()
            .border_1()
            .border_color(rgb(BORDER))
            .bg(if enabled {
                rgb(0x24242b)
            } else {
                rgb(0x1a1a20)
            })
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(10.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(if enabled { rgb(TEXT) } else { rgb(0x6f6f78) })
            .child(label);
        if enabled {
            button = button
                .cursor_pointer()
                .hover(|style| style.bg(rgb(0x30303a)))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.activate(action);
                    cx.notify();
                }));
        }
        button.into_any_element()
    }

    fn error_bar(&self) -> gpui::Div {
        div()
            .px(px(12.0))
            .py(px(6.0))
            .border_b_1()
            .border_color(rgb(BORDER))
            .text_size(px(11.0))
            .text_color(rgb(ERROR))
            .child(self.error.clone().unwrap_or_default())
    }

    fn empty_state(&self, cx: &mut Context<Self>) -> gpui::Div {
        status_panel(
            "No bookmarks",
            "Add a bookmark to mark the current playback position.",
            false,
        )
        .child(self.button(
            "bookmarks-empty-add",
            "Add bookmark",
            PanelAction::Add,
            true,
            cx,
        ))
    }

    fn list(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        div()
            .id("bookmarks-list")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .p(px(6.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .children((0..self.rows.len()).map(|index| self.row(index, cx)))
    }

    fn row(&self, index: usize, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let row = &self.rows[index];
        let selected = self.selected_id == Some(row.id);
        let editing = selected && self.draft.is_some();
        let label = if editing {
            let draft = self.draft.as_ref().expect("draft checked above");
            let text = draft.text();
            format!("{}|{}", &text[..draft.cursor()], &text[draft.cursor()..])
        } else {
            row.label.clone()
        };
        div()
            .id(ElementId::named_usize("bookmarks-row", index))
            .h(px(52.0))
            .px(px(10.0))
            .rounded_md()
            .border_1()
            .border_color(if selected { rgb(ACCENT) } else { rgb(BORDER) })
            .bg(if selected {
                rgb(0x243052)
            } else {
                rgb(SURFACE)
            })
            .flex()
            .items_center()
            .gap(px(12.0))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(0x24242b)))
            .child(
                div()
                    .w(px(68.0))
                    .flex_shrink_0()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(ACCENT))
                    .child(row.time.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(12.0))
                    .text_color(rgb(TEXT))
                    .child(label),
            )
            .child(
                div()
                    .w(px(150.0))
                    .flex_shrink_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(10.0))
                    .text_color(rgb(MUTED))
                    .child(if row.chapter.is_empty() {
                        "No chapter".to_owned()
                    } else {
                        row.chapter.clone()
                    }),
            )
            .child(
                div()
                    .w(px(86.0))
                    .flex_shrink_0()
                    .text_size(px(10.0))
                    .text_color(rgb(MUTED))
                    .child(row.created.clone()),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.select_row(index);
                cx.notify();
            }))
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
            .gap(px(14.0))
            .text_size(px(9.5))
            .text_color(rgb(0x74747e))
            .child("Up/Down  Navigate")
            .child("Enter  Seek")
            .child("F2  Rename")
            .child("Delete  Remove")
            .child("Esc  Close")
    }
}

fn status_panel(title: &'static str, body: &'static str, error: bool) -> gpui::Div {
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
                .text_color(if error { rgb(ERROR) } else { rgb(TEXT) })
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
    use crate::bookmarks::AddBookmark;

    const MEDIA: &str = "C:/videos/movie.mkv";
    const CREATED: i64 = 1_700_000_000; // 2023-11-14 UTC

    fn chapters() -> Vec<Chapter> {
        vec![
            Chapter {
                start_seconds: 0.0,
                title: "Act One".into(),
            },
            Chapter {
                start_seconds: 60.0,
                title: "Act Two".into(),
            },
        ]
    }

    fn add(store: &mut BookmarkStore, position: f64, label: Option<&str>) -> u64 {
        store
            .add(
                &bookmarks::media_key(MEDIA),
                AddBookmark {
                    position_seconds: position,
                    duration_seconds: Some(200.0),
                    label: label.map(str::to_owned),
                    created_at: CREATED,
                    chapter: None,
                },
            )
            .unwrap()
            .id
    }

    fn seeded() -> (BookmarksView, u64, u64, u64) {
        let media = bookmarks::media_key(MEDIA);
        let mut store = BookmarkStore::new();
        // Insert out of order: the panel must sort by position.
        let at_100 = add(&mut store, 100.0, Some("finale"));
        let at_10 = add(&mut store, 10.0, Some("intro"));
        let at_50 = add(&mut store, 50.0, None);
        let mut view = BookmarksView::new();
        view.set_state(Some(&media), &store, 42.0, 200.0, chapters());
        (view, at_10, at_50, at_100)
    }

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    #[test]
    fn rows_are_sorted_and_show_time_chapter_label_and_date() {
        let (view, _, _, _) = seeded();
        let rows = view.rows();
        assert_eq!(
            rows.iter().map(|row| row.position_secs).collect::<Vec<_>>(),
            vec![10.0, 50.0, 100.0]
        );
        assert_eq!(rows[0].time, "0:10");
        assert_eq!(rows[0].label, "intro");
        assert_eq!(rows[0].chapter, "Ch 1 · Act One");
        assert_eq!(rows[0].created, "2023-11-14");
        // Stored chapter wins; a missing one falls back to host chapters.
        assert_eq!(rows[2].chapter, "Ch 2 · Act Two");
        assert_eq!(rows[2].label, "finale");
        assert_eq!(view.rows()[1].label, "0:50");
    }

    #[test]
    fn navigation_and_selection_follow_position_order() {
        let (mut view, at_10, at_50, _) = seeded();
        assert!(view.handle_key(&key("down")));
        assert_eq!(view.selected().unwrap().id, at_10);
        assert!(view.handle_key(&key("down")));
        assert_eq!(view.selected().unwrap().id, at_50);
        assert!(view.handle_key(&key("down")));
        assert_eq!(view.selected().unwrap().id, view.rows()[2].id);
        // Clamp at the end, then back to the start.
        assert!(view.handle_key(&key("down")));
        assert_eq!(view.selected().unwrap().id, view.rows()[2].id);
        assert!(view.handle_key(&key("up")));
        assert_eq!(view.selected().unwrap().id, at_50);
        assert!(view.handle_key(&key("up")));
        assert!(view.handle_key(&key("up")));
        assert_eq!(view.selected().unwrap().id, at_10);
    }

    #[test]
    fn keys_emit_seek_rename_delete_and_close_events() {
        let (mut view, at_10, _, _) = seeded();
        assert!(view.select(at_10));
        assert!(view.handle_key(&key("enter")));
        assert_eq!(view.events(), vec![BookmarksEvent::Seek(10.0)]);

        assert!(view.handle_key(&key("f2")));
        assert!(view.is_renaming());
        assert!(view.handle_key(&key("ctrl-a")));
        for character in "opening".chars() {
            assert!(view.handle_key(&key(&character.to_string())));
        }
        assert!(view.handle_key(&key("enter")));
        assert_eq!(
            view.events(),
            vec![BookmarksEvent::Rename {
                id: at_10,
                label: "opening".into()
            }]
        );
        assert!(!view.is_renaming());

        assert!(view.handle_key(&key("delete")));
        assert_eq!(view.events(), vec![BookmarksEvent::Delete(at_10)]);
        assert!(view.selected().is_none());

        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.events(), vec![BookmarksEvent::Close]);
        assert!(view.events().is_empty());
    }

    #[test]
    fn toolbar_actions_emit_add_export_import_and_close() {
        let (mut view, at_10, _, _) = seeded();
        view.activate(PanelAction::Export);
        view.activate(PanelAction::Import);
        view.activate(PanelAction::Close);
        view.activate(PanelAction::Add);
        assert_eq!(
            view.events(),
            vec![
                BookmarksEvent::Export,
                BookmarksEvent::Import,
                BookmarksEvent::Close,
                // Position 42 falls in chapter 1, so auto-label matches the store.
                BookmarksEvent::Add {
                    label: "Chapter 1".into()
                },
            ]
        );

        view.set_state(
            Some(&bookmarks::media_key(MEDIA)),
            &BookmarkStore::new(),
            42.0,
            200.0,
            Vec::new(),
        );
        view.events();
        view.activate(PanelAction::Add);
        assert_eq!(
            view.events(),
            vec![BookmarksEvent::Add {
                label: "0:42".into()
            }]
        );

        assert!(!view.select(at_10)); // stale selection was dropped on refresh
    }

    #[test]
    fn add_rejects_invalid_position_duplicate_missing_media_and_cap() {
        let (mut view, _, _, _) = seeded();
        view.set_state(
            Some(&bookmarks::media_key(MEDIA)),
            &seeded_store(),
            10.5,
            200.0,
            chapters(),
        );
        view.activate(PanelAction::Add);
        assert_eq!(
            view.error(),
            Some("A bookmark already exists near this position.")
        );
        assert!(view.events().is_empty());

        view.set_state(
            Some(&bookmarks::media_key(MEDIA)),
            &seeded_store(),
            300.0,
            200.0,
            chapters(),
        );
        view.activate(PanelAction::Add);
        assert_eq!(view.error(), Some("Position is beyond the media duration."));

        view.set_state(
            Some(&bookmarks::media_key(MEDIA)),
            &seeded_store(),
            f64::NAN,
            200.0,
            chapters(),
        );
        view.activate(PanelAction::Add);
        assert_eq!(view.error(), Some("Playback position is unavailable."));

        view.set_state(None, &seeded_store(), 42.0, 200.0, chapters());
        view.activate(PanelAction::Add);
        assert_eq!(view.error(), Some("No media is loaded."));

        let mut full = BookmarkStore::new();
        for index in 0..MAX_BOOKMARKS_PER_MEDIA {
            add(&mut full, index as f64 * 2.0, None);
        }
        view.set_state(
            Some(&bookmarks::media_key(MEDIA)),
            &full,
            500.0,
            2000.0,
            Vec::new(),
        );
        view.activate(PanelAction::Add);
        assert_eq!(view.error(), Some("Bookmark limit reached for this media."));
        assert!(view.events().is_empty());
    }

    fn seeded_store() -> BookmarkStore {
        let mut store = BookmarkStore::new();
        add(&mut store, 10.0, Some("intro"));
        add(&mut store, 50.0, None);
        add(&mut store, 100.0, Some("finale"));
        store
    }

    #[test]
    fn rename_validation_keeps_draft_open_until_label_is_valid() {
        let (mut view, at_10, _, _) = seeded();
        assert!(view.select(at_10));
        assert!(view.handle_key(&key("f2")));
        assert!(view.handle_key(&key("ctrl-a")));
        assert!(view.handle_key(&key("backspace")));
        assert!(view.handle_key(&key("enter")));
        assert_eq!(view.error(), Some("Label cannot be empty."));
        assert!(view.is_renaming());
        assert!(view.events().is_empty());

        for character in "climax".chars() {
            assert!(view.handle_key(&key(&character.to_string())));
        }
        assert!(view.handle_key(&key("enter")));
        assert_eq!(
            view.events(),
            vec![BookmarksEvent::Rename {
                id: at_10,
                label: "climax".into()
            }]
        );
        assert_eq!(view.error(), None);

        // Escape cancels without emitting, and does not close the panel.
        assert!(view.select(at_10));
        assert!(view.handle_key(&key("f2")));
        assert!(view.handle_key(&key("escape")));
        assert!(!view.is_renaming());
        assert!(view.events().is_empty());
    }

    #[test]
    fn labels_are_trimmed_and_control_characters_removed() {
        assert_eq!(
            validate_label("  hello\u{1}\tworld "),
            Ok("helloworld".into())
        );
        assert_eq!(validate_label("   "), Err("Label cannot be empty."));
        assert_eq!(
            validate_label(&"x".repeat(MAX_LABEL_BYTES + 1)),
            Err("Label is too long.")
        );
        assert!(validate_label(&"x".repeat(MAX_LABEL_BYTES)).is_ok());
    }

    #[test]
    fn empty_panel_has_no_bookmark_actions() {
        let media = bookmarks::media_key(MEDIA);
        let mut view = BookmarksView::new();
        view.set_state(Some(&media), &BookmarkStore::new(), 42.0, 200.0, Vec::new());
        assert!(view.is_empty());
        assert!(view.selected().is_none());
        for name in ["up", "down", "enter", "delete", "f2"] {
            assert!(!view.handle_key(&key(name)), "{name} should be inert");
        }
        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.events(), vec![BookmarksEvent::Close]);
    }

    #[test]
    fn time_and_date_formatting() {
        assert_eq!(format_time(0.0), "0:00");
        assert_eq!(format_time(9.9), "0:09");
        assert_eq!(format_time(59.0), "0:59");
        assert_eq!(format_time(60.0), "1:00");
        assert_eq!(format_time(605.0), "10:05");
        assert_eq!(format_time(3600.0), "1:00:00");
        assert_eq!(format_time(3661.0), "1:01:01");
        assert_eq!(format_time(-12.0), "0:00");
        assert_eq!(format_time(f64::NAN), "0:00");
        assert_eq!(format_time(f64::INFINITY), "0:00");

        assert_eq!(format_date(0), "1970-01-01");
        assert_eq!(format_date(CREATED), "2023-11-14");
        assert_eq!(format_date(-1), "1969-12-31");
        assert_eq!(format_date(951_782_400), "2000-02-29");
    }
}

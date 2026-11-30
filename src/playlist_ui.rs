//! UI-framework-free playlist / queue panel model.
//!
//! The renderer owns GPUI elements, file dialogs and playback; this module owns
//! only queue order, selection, filtering, mode display and action availability.
//! Identity is a `QueueItem::safe_key`, so a sort, filter or reorder cannot
//! silently retarget the selection or the current track. No files are read or
//! written here: the save/load hooks only produce paths and export data for the
//! caller to hand to [`crate::playlist_io`].

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use crate::library_ui::{KeyStep, SelectModifiers};
use crate::playback_session::{PlaybackSession, QueueItem, RepeatMode, NET_KEY_PREFIX};
use crate::player::{self, format_time};
use crate::playlist_io::{M3uEntry, MAX_ENTRIES};

/// Hard cap on queue rows; matches the playlist/queue file limit.
pub const MAX_ROWS: usize = MAX_ENTRIES;
/// Hard cap on a rendered title or location, in bytes.
pub const MAX_LABEL_BYTES: usize = 1024;

/// One rendered row. `index` is the position in the underlying queue, not the
/// visible row position, so a filter never renumbers the playlist.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaylistRow {
    pub index: usize,
    pub title: String,
    /// Local path text or a redacted network URL. Never contains credentials.
    pub location: String,
    pub duration: f64,
    pub duration_label: String,
    /// True for the item at `current_index`.
    pub current: bool,
    /// True only for the current item while the caller reports playback.
    pub playing: bool,
    /// Caller-marked item that failed to open.
    pub missing: bool,
    pub selected: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortMode {
    Title,
    Path,
    Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ActionKind {
    Play,
    MoveUp,
    MoveDown,
    Remove,
    ClearExceptCurrent,
    Dedupe,
    CycleRepeat,
    ShufflePreview,
    SavePlaylist,
    LoadPlaylist,
}

impl ActionKind {
    pub const ALL: [Self; 10] = [
        Self::Play,
        Self::MoveUp,
        Self::MoveDown,
        Self::Remove,
        Self::ClearExceptCurrent,
        Self::Dedupe,
        Self::CycleRepeat,
        Self::ShufflePreview,
        Self::SavePlaylist,
        Self::LoadPlaylist,
    ];
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub kind: ActionKind,
    pub enabled: bool,
    /// Present only when `enabled` is false; safe to show in a tooltip.
    pub reason: Option<&'static str>,
}

impl Action {
    fn new(kind: ActionKind, reason: Option<&'static str>) -> Self {
        Self {
            kind,
            enabled: reason.is_none(),
            reason,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlaylistUi {
    queue: Vec<QueueItem>,
    current_index: usize,
    repeat: RepeatMode,
    shuffle: bool,
    shuffle_seed: u64,
    playing: bool,
    /// Keyed by `QueueItem::safe_key`; `<= 0` means unknown.
    durations: BTreeMap<String, f64>,
    missing: BTreeSet<String>,
    filter: String,
    /// Queue indices behind the visible rows, in display order.
    visible: Vec<usize>,
    /// Visible row position.
    cursor: Option<usize>,
    anchor: Option<String>,
    selected: BTreeSet<String>,
}

impl PlaylistUi {
    pub fn new(items: Vec<QueueItem>, current_index: usize) -> Self {
        let mut queue = items;
        queue.truncate(MAX_ROWS);
        let mut ui = Self {
            queue,
            current_index,
            repeat: RepeatMode::Off,
            shuffle: false,
            shuffle_seed: 0,
            playing: false,
            durations: BTreeMap::new(),
            missing: BTreeSet::new(),
            filter: String::new(),
            visible: Vec::new(),
            cursor: None,
            anchor: None,
            selected: BTreeSet::new(),
        };
        ui.reindex(None);
        ui
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn current_index(&self) -> usize {
        self.current_index
    }

    pub fn current_item(&self) -> Option<&QueueItem> {
        self.queue.get(self.current_index)
    }

    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }

    pub fn filter(&self) -> &str {
        &self.filter
    }

    pub fn repeat(&self) -> RepeatMode {
        self.repeat
    }

    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    /// Rows currently visible under the filter, in queue/display order.
    pub fn rows(&self) -> Vec<PlaylistRow> {
        self.visible
            .iter()
            .map(|&index| {
                let item = &self.queue[index];
                let key = item_key(item);
                let duration = self
                    .durations
                    .get(&key)
                    .copied()
                    .filter(|d| d.is_finite() && *d >= 0.0)
                    .unwrap_or(-1.0);
                PlaylistRow {
                    index,
                    title: truncate_utf8(&item_title(item), MAX_LABEL_BYTES).to_owned(),
                    location: truncate_utf8(&safe_location(item), MAX_LABEL_BYTES).to_owned(),
                    duration,
                    duration_label: format_time(duration),
                    current: index == self.current_index,
                    playing: self.playing && index == self.current_index,
                    missing: self.missing.contains(&key),
                    selected: self.selected.contains(&key),
                }
            })
            .collect()
    }

    /// Visible row positions whose items are selected.
    pub fn selected_indices(&self) -> Vec<usize> {
        self.visible
            .iter()
            .enumerate()
            .filter_map(|(pos, &index)| {
                self.selected
                    .contains(&item_key(&self.queue[index]))
                    .then_some(pos)
            })
            .collect()
    }

    pub fn selected_keys(&self) -> &BTreeSet<String> {
        &self.selected
    }

    // ---- playback-facing state ------------------------------------------------

    /// Playback is owned by the caller; this only marks the current row.
    pub fn set_playing(&mut self, playing: bool) {
        self.playing = playing;
    }

    pub fn set_repeat(&mut self, repeat: RepeatMode) {
        self.repeat = repeat;
    }

    /// Display order used by action labels: Off -> All -> One -> Off.
    pub fn cycle_repeat(&mut self) -> RepeatMode {
        self.repeat = match self.repeat {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        };
        self.repeat
    }

    pub fn repeat_label(&self) -> &'static str {
        match self.repeat {
            RepeatMode::Off => "Off",
            RepeatMode::All => "All",
            RepeatMode::One => "One",
        }
    }

    pub fn set_shuffle(&mut self, shuffle: bool, seed: u64) {
        self.shuffle = shuffle;
        self.shuffle_seed = seed;
    }

    pub fn shuffle_label(&self) -> &'static str {
        if self.shuffle {
            "On"
        } else {
            "Off"
        }
    }

    /// Queue indices in playback order, including the active shuffle setting.
    pub fn playback_order(&self) -> Vec<usize> {
        self.session_view().order()
    }

    /// Seeded preview of a shuffled order; never mutates the queue or mode.
    pub fn shuffle_preview(&self, seed: u64) -> Vec<usize> {
        let mut view = self.session_view();
        view.shuffle = true;
        view.shuffle_seed = seed;
        view.order()
    }

    /// Next/prev follow `PlaybackSession`: repeat One restarts in place,
    /// repeat All wraps, otherwise the ends are terminal, and shuffle steers
    /// the order via the same seeded Fisher-Yates.
    pub fn next_index(&self) -> Option<usize> {
        self.session_view().next_index()
    }

    pub fn prev_index(&self) -> Option<usize> {
        self.session_view().prev_index()
    }

    /// Jump straight to a queue index. Out-of-range jumps are rejected.
    pub fn jump_to(&mut self, index: usize) -> bool {
        if index >= self.queue.len() || index == self.current_index {
            return false;
        }
        self.current_index = index;
        true
    }

    /// Mirror just enough of a playback session to reuse its navigation and
    /// shuffle decisions rather than duplicating the constants here.
    fn session_view(&self) -> PlaybackSession {
        let mut session = PlaybackSession::new(self.queue.clone(), self.current_index, 1.0, 0);
        session.repeat = self.repeat;
        session.shuffle = self.shuffle;
        session.shuffle_seed = self.shuffle_seed;
        session
    }

    // ---- row metadata ---------------------------------------------------------

    /// Caller-supplied duration for a queue index; negative/unknown clears it.
    pub fn set_duration(&mut self, index: usize, seconds: f64) -> bool {
        let Some(item) = self.queue.get(index) else {
            return false;
        };
        let key = item_key(item);
        if seconds.is_finite() && seconds >= 0.0 {
            self.durations.insert(key, seconds);
        } else {
            self.durations.remove(&key);
        }
        true
    }

    /// Mark (or unmark) an item that failed to open. Keyed so a reorder keeps it.
    pub fn set_missing(&mut self, index: usize, missing: bool) -> bool {
        let Some(item) = self.queue.get(index) else {
            return false;
        };
        let key = item_key(item);
        if missing {
            self.missing.insert(key);
        } else {
            self.missing.remove(&key);
        }
        true
    }

    // ---- filter and keyboard selection ---------------------------------------

    pub fn set_filter(&mut self, text: &str) {
        let cursor_key = self.cursor_key();
        let lowered = text.to_lowercase();
        self.filter = truncate_utf8(&lowered, MAX_LABEL_BYTES).to_owned();
        self.reindex(cursor_key);
    }

    pub fn clear_filter(&mut self) {
        self.set_filter("");
    }

    pub fn move_cursor(&mut self, step: KeyStep, page_size: usize) -> bool {
        if self.visible.is_empty() {
            return false;
        }
        let page_size = page_size.max(1);
        let last = self.visible.len() - 1;
        let current = self.cursor.unwrap_or(0);
        let next = match step {
            KeyStep::Up => current.saturating_sub(1),
            KeyStep::Down => (current + 1).min(last),
            KeyStep::Home => 0,
            KeyStep::End => last,
            KeyStep::PageUp => current.saturating_sub(page_size),
            KeyStep::PageDown => (current + page_size).min(last),
        };
        let changed = next != current;
        self.cursor = Some(next);
        changed
    }

    /// Select the cursor row. Ctrl toggles, Shift extends from the anchor.
    pub fn select_current(&mut self, modifiers: SelectModifiers) {
        let Some(pos) = self.cursor else {
            return;
        };
        self.select_index(pos, modifiers);
    }

    pub fn select_index(&mut self, pos: usize, modifiers: SelectModifiers) {
        let Some(&index) = self.visible.get(pos) else {
            return;
        };
        let key = item_key(&self.queue[index]);
        if modifiers.control {
            if !self.selected.remove(&key) {
                self.selected.insert(key.clone());
            }
            self.anchor = Some(key);
        } else if modifiers.shift {
            self.selected.clear();
            let from = self
                .anchor
                .as_ref()
                .and_then(|anchor| {
                    self.visible
                        .iter()
                        .position(|&i| item_key(&self.queue[i]) == *anchor)
                })
                .unwrap_or(pos);
            let (low, high) = (from.min(pos), from.max(pos));
            for &i in &self.visible[low..=high] {
                self.selected.insert(item_key(&self.queue[i]));
            }
            self.anchor = Some(key);
        } else {
            self.selected.clear();
            self.selected.insert(key.clone());
            self.anchor = Some(key);
        }
        self.cursor = Some(pos);
    }

    /// Select every visible row (or clear when none are selected).
    pub fn select_all(&mut self) {
        if self.selected_indices().len() == self.visible.len() && !self.visible.is_empty() {
            self.clear_selection();
        } else {
            self.selected = self
                .visible
                .iter()
                .map(|&i| item_key(&self.queue[i]))
                .collect();
        }
    }

    pub fn clear_selection(&mut self) {
        self.selected.clear();
        self.anchor = None;
    }

    /// Jump to the cursor/selected row, returning its queue index.
    pub fn activate_current(&mut self) -> Option<usize> {
        let index = self.active_queue_index()?;
        self.jump_to(index).then_some(index)
    }

    fn active_queue_index(&self) -> Option<usize> {
        self.cursor
            .and_then(|pos| self.visible.get(pos))
            .copied()
            .or_else(|| {
                self.selected_indices()
                    .first()
                    .and_then(|&pos| self.visible.get(pos))
                    .copied()
            })
    }

    fn cursor_key(&self) -> Option<String> {
        self.cursor
            .and_then(|pos| self.visible.get(pos))
            .and_then(|&i| self.queue.get(i))
            .map(item_key)
            .or_else(|| self.selected.iter().next().cloned())
    }

    // ---- reordering and removal ----------------------------------------------

    pub fn move_up(&mut self) -> bool {
        let Some(from) = self.active_queue_index().filter(|&i| i > 0) else {
            return false;
        };
        self.move_active_to(from - 1)
    }

    pub fn move_down(&mut self) -> bool {
        let Some(from) = self.active_queue_index() else {
            return false;
        };
        if from + 1 >= self.queue.len() {
            return false;
        }
        self.move_active_to(from + 1)
    }

    /// Drag the active item to an absolute queue index.
    pub fn move_active_to(&mut self, target: usize) -> bool {
        let Some(from) = self.active_queue_index() else {
            return false;
        };
        if self.queue.len() < 2 || from >= self.queue.len() {
            return false;
        }
        let target = target.min(self.queue.len() - 1);
        if target == from {
            return false;
        }
        let cursor_key = self.cursor_key();
        let current_key = self.current_item().map(item_key);
        let mut items = std::mem::take(&mut self.queue);
        let moving = items.remove(from);
        items.insert(target, moving);
        self.replace_queue(items, current_key, cursor_key);
        true
    }

    /// Remove selected items, keeping the current track (or its successor).
    pub fn remove_selected(&mut self) -> bool {
        let keys: BTreeSet<String> = self
            .selected_indices()
            .into_iter()
            .filter_map(|pos| self.visible.get(pos))
            .filter_map(|&i| self.queue.get(i))
            .map(item_key)
            .collect();
        if keys.is_empty() {
            return false;
        }
        let cursor_key = self.cursor_key();
        let current_key = self.current_item().map(item_key);
        let items = std::mem::take(&mut self.queue)
            .into_iter()
            .filter(|item| !keys.contains(&item_key(item)))
            .collect();
        self.selected.clear();
        self.anchor = None;
        self.replace_queue(items, current_key, cursor_key);
        true
    }

    /// Remove one queue index (not a visible row position).
    pub fn remove(&mut self, index: usize) -> bool {
        if index >= self.queue.len() {
            return false;
        }
        let cursor_key = self.cursor_key();
        let current_key = self.current_item().map(item_key);
        let mut items = std::mem::take(&mut self.queue);
        items.remove(index);
        self.replace_queue(items, current_key, cursor_key);
        true
    }

    /// Keep only the current item, moving it to index 0.
    pub fn clear_except_current(&mut self) -> bool {
        if self.queue.len() <= 1 {
            return false;
        }
        let Some(current) = self.current_item().cloned() else {
            return false;
        };
        let kept_key = item_key(&current);
        self.selected.clear();
        self.anchor = None;
        self.replace_queue(vec![current], None, Some(kept_key));
        true
    }

    /// Drop duplicate paths/URLs, keeping the first occurrence. Returns how
    /// many were dropped.
    pub fn dedupe(&mut self) -> usize {
        let cursor_key = self.cursor_key();
        let current_key = self.current_item().map(item_key);
        let before = self.queue.len();
        let mut seen = HashSet::new();
        let items = std::mem::take(&mut self.queue)
            .into_iter()
            .filter(|item| seen.insert(dedupe_key(item)))
            .collect();
        self.replace_queue(items, current_key, cursor_key);
        before - self.queue.len()
    }

    pub fn sort(&mut self, mode: SortMode) {
        let cursor_key = self.cursor_key();
        let current_key = self.current_item().map(item_key);
        let durations = &self.durations;
        let mut items = std::mem::take(&mut self.queue);
        items.sort_by(|a, b| {
            let tie = || item_key(a).cmp(&item_key(b));
            match mode {
                SortMode::Title => item_title(a)
                    .to_lowercase()
                    .cmp(&item_title(b).to_lowercase())
                    .then_with(tie),
                SortMode::Path => a
                    .location()
                    .to_lowercase()
                    .cmp(&b.location().to_lowercase())
                    .then_with(tie),
                SortMode::Duration => {
                    let duration = |item: &QueueItem| {
                        durations
                            .get(&item_key(item))
                            .copied()
                            .filter(|d| d.is_finite() && *d >= 0.0)
                            .unwrap_or(f64::INFINITY)
                    };
                    duration(a).total_cmp(&duration(b)).then_with(tie)
                }
            }
        });
        self.replace_queue(items, current_key, cursor_key);
    }

    fn replace_queue(
        &mut self,
        items: Vec<QueueItem>,
        current_key: Option<String>,
        cursor_key: Option<String>,
    ) {
        let fallback = self.current_index;
        self.queue = items;
        self.current_index = current_key
            .and_then(|key| self.queue.iter().position(|item| item_key(item) == key))
            .unwrap_or_else(|| fallback.min(self.queue.len().saturating_sub(1)));
        self.reindex(cursor_key);
    }

    fn reindex(&mut self, cursor_key: Option<String>) {
        self.current_index = self.current_index.min(self.queue.len().saturating_sub(1));
        let live: BTreeSet<String> = self.queue.iter().map(item_key).collect();
        self.durations.retain(|key, _| live.contains(key));
        self.missing.retain(|key| live.contains(key));
        self.selected.retain(|key| live.contains(key));
        let query = self.filter.clone();
        let visible: Vec<usize> = self
            .queue
            .iter()
            .enumerate()
            .filter(|(_, item)| self.matches_filter(item, &query))
            .map(|(i, _)| i)
            .take(MAX_ROWS)
            .collect();
        self.visible = visible;
        self.cursor = cursor_key.and_then(|key| {
            self.visible
                .iter()
                .position(|&i| item_key(&self.queue[i]) == key)
        });
        if self.anchor.as_ref().is_some_and(|key| {
            !self
                .visible
                .iter()
                .any(|&i| item_key(&self.queue[i]) == *key)
        }) {
            self.anchor = None;
        }
    }

    fn matches_filter(&self, item: &QueueItem, query: &str) -> bool {
        query.is_empty()
            || item_title(item).to_lowercase().contains(query)
            || safe_location(item).to_lowercase().contains(query)
    }

    // ---- actions and save/load hooks -----------------------------------------

    pub fn context_actions(&self) -> Vec<Action> {
        let active = self.active_queue_index();
        let empty = self.queue.is_empty();
        let single = self.queue.len() <= 1;
        let no_selection = || Some("select an item first");
        vec![
            Action::new(ActionKind::Play, active.map_or_else(no_selection, |_| None)),
            Action::new(
                ActionKind::MoveUp,
                match active {
                    None => no_selection(),
                    Some(0) => Some("already at the top"),
                    Some(_) => None,
                },
            ),
            Action::new(
                ActionKind::MoveDown,
                match active {
                    None => no_selection(),
                    Some(i) if i + 1 >= self.queue.len() => Some("already at the bottom"),
                    Some(_) => None,
                },
            ),
            Action::new(
                ActionKind::Remove,
                if self.selected_indices().is_empty() {
                    no_selection()
                } else {
                    None
                },
            ),
            Action::new(
                ActionKind::ClearExceptCurrent,
                if empty {
                    Some("queue is empty")
                } else if single {
                    Some("nothing to clear")
                } else {
                    None
                },
            ),
            Action::new(ActionKind::Dedupe, empty.then_some("queue is empty")),
            Action::new(ActionKind::CycleRepeat, empty.then_some("queue is empty")),
            Action::new(
                ActionKind::ShufflePreview,
                single.then_some("queue needs at least two items"),
            ),
            Action::new(ActionKind::SavePlaylist, empty.then_some("queue is empty")),
            Action::new(ActionKind::LoadPlaylist, None),
        ]
    }

    /// Suggested `.m3u8` path for an M3U save. Never creates or touches a file.
    pub fn save_playlist_path(&self, base: &Path, name: &str) -> Option<PathBuf> {
        playlist_path(base, name)
    }

    /// Suggested path for a playlist load dialog, using the same safe name.
    pub fn load_playlist_path(&self, base: &Path, name: &str) -> Option<PathBuf> {
        playlist_path(base, name)
    }

    /// Data for the caller to pass to `playlist_io::export_m3u8`. No I/O here.
    pub fn playlist_entries(&self) -> Vec<M3uEntry> {
        self.queue
            .iter()
            .map(|item| M3uEntry {
                location: match item {
                    QueueItem::Local(path) => path.clone(),
                    QueueItem::Net(_) => PathBuf::from(item.location()),
                },
                title: truncate_utf8(&item_title(item), MAX_LABEL_BYTES).to_owned(),
                duration: self.durations.get(&item_key(item)).copied().unwrap_or(-1.0),
            })
            .collect()
    }
}

fn item_key(item: &QueueItem) -> String {
    item.safe_key()
}

fn dedupe_key(item: &QueueItem) -> String {
    match item {
        QueueItem::Local(path) => player::path_key(path),
        QueueItem::Net(_) => item.safe_key(),
    }
}

/// Local paths keep their text; network items lose userinfo, query and fragment.
fn safe_location(item: &QueueItem) -> String {
    match item {
        QueueItem::Local(path) => path.to_string_lossy().into_owned(),
        QueueItem::Net(url) if url.starts_with(NET_KEY_PREFIX) => url.clone(),
        QueueItem::Net(url) if url.contains("://") => {
            let known = crate::probe::redact_urls_in_text(url);
            if known.as_ref() == url {
                // Schemes the shared redactor does not know still must not
                // expose userinfo, query or fragment in a row.
                unknown_scheme_display(url)
            } else {
                known.into_owned()
            }
        }
        QueueItem::Net(url) => format!("{}?<redacted>", url.split('?').next().unwrap_or(url)),
    }
}

fn unknown_scheme_display(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "<redacted>".to_owned();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let host = rest[..authority_end].rsplit('@').next().unwrap_or("");
    format!("{}://{}…?<redacted>", scheme.to_ascii_lowercase(), host)
}

fn item_title(item: &QueueItem) -> String {
    match item {
        QueueItem::Local(path) => player::title_of(path),
        QueueItem::Net(url) if url.starts_with(NET_KEY_PREFIX) => "Network stream".to_owned(),
        QueueItem::Net(url) => {
            let head = url.split(['?', '#']).next().unwrap_or(url);
            // Drop the authority first: an authority-only URL must not turn
            // `user:password@host` into the row title.
            let rest = head.split_once("://").map_or(head, |(_, rest)| rest);
            let path = rest.find('/').map(|at| &rest[at + 1..]).unwrap_or("");
            let segment = path.rsplit(['/', '\\']).next().unwrap_or("").trim();
            if segment.is_empty() {
                "Network stream".to_owned()
            } else {
                segment.to_owned()
            }
        }
    }
}

fn playlist_path(base: &Path, name: &str) -> Option<PathBuf> {
    let stem: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '/' | '\\') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let stem = truncate_utf8(&stem, MAX_LABEL_BYTES);
    (!stem.is_empty()).then(|| base.join(format!("{stem}.m3u8")))
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ui(items: &[&str], current: usize) -> PlaylistUi {
        PlaylistUi::new(
            items.iter().map(|s| QueueItem::from_location(*s)).collect(),
            current,
        )
    }

    fn locations(model: &PlaylistUi) -> Vec<String> {
        model.rows().into_iter().map(|row| row.location).collect()
    }

    #[test]
    fn reorder_keeps_current_track_and_cursor_on_the_moved_item() {
        let mut model = ui(&["a.mp4", "b.mp4", "c.mp4"], 1);
        model.select_index(0, SelectModifiers::default());
        assert!(model.move_down());
        assert_eq!(locations(&model), vec!["b.mp4", "a.mp4", "c.mp4"]);
        assert_eq!(model.current_index(), 0);
        assert_eq!(model.cursor(), Some(1));

        model.select_index(2, SelectModifiers::default());
        assert!(model.move_active_to(0));
        assert_eq!(locations(&model), vec!["c.mp4", "b.mp4", "a.mp4"]);
        assert_eq!(model.current_index(), 1);

        model.select_index(0, SelectModifiers::default());
        assert!(!model.move_up());
        model.select_index(2, SelectModifiers::default());
        assert!(!model.move_down());
        assert!(!model.move_active_to(99));
    }

    #[test]
    fn multi_select_toggle_and_range_follow_modifiers() {
        let mut model = ui(&["a", "b", "c", "d"], 0);
        model.select_index(0, SelectModifiers::default());
        model.select_index(
            2,
            SelectModifiers {
                shift: true,
                ..Default::default()
            },
        );
        assert_eq!(model.selected_indices(), vec![0, 1, 2]);

        model.select_index(
            3,
            SelectModifiers {
                control: true,
                ..Default::default()
            },
        );
        assert_eq!(model.selected_indices(), vec![0, 1, 2, 3]);
        model.select_index(
            1,
            SelectModifiers {
                control: true,
                ..Default::default()
            },
        );
        assert_eq!(model.selected_indices(), vec![0, 2, 3]);

        model.select_index(0, SelectModifiers::default());
        model.select_index(
            3,
            SelectModifiers {
                shift: true,
                ..Default::default()
            },
        );
        assert_eq!(model.selected_indices(), vec![0, 1, 2, 3]);
        model.clear_selection();
        assert!(model.selected_indices().is_empty());
        model.select_all();
        assert_eq!(model.selected_indices().len(), 4);
        model.select_all();
        assert!(model.selected_indices().is_empty());
    }

    #[test]
    fn remove_and_clear_except_current_keep_the_current_track() {
        let mut model = ui(&["a", "b", "c", "d"], 3);
        model.select_index(1, SelectModifiers::default());
        assert!(model.remove_selected());
        assert_eq!(locations(&model), vec!["a", "c", "d"]);
        assert_eq!(model.current_index(), 2);
        assert!(model.selected_indices().is_empty());

        assert!(model.clear_except_current());
        assert_eq!(locations(&model), vec!["d"]);
        assert_eq!(model.current_index(), 0);
        assert!(!model.clear_except_current());
        assert!(!model.remove_selected());

        let mut model = ui(&["a", "b", "c"], 1);
        model.select_index(1, SelectModifiers::default());
        assert!(model.remove_selected());
        assert_eq!(model.current_index(), 1);
        assert_eq!(model.current_item(), Some(&QueueItem::from_location("c")));
    }

    #[test]
    fn filter_restores_selection_and_cursor_by_key() {
        let mut model = ui(&["alpha.mp4", "beta.mp4", "gamma.mp4"], 0);
        model.select_index(2, SelectModifiers::default());
        model.set_filter("beta");
        assert_eq!(locations(&model), vec!["beta.mp4"]);
        assert!(model.selected_indices().is_empty());
        assert_eq!(model.cursor(), None);

        model.clear_filter();
        assert_eq!(
            locations(&model),
            vec!["alpha.mp4", "beta.mp4", "gamma.mp4"]
        );
        assert_eq!(model.selected_indices(), vec![2]);
        assert_eq!(model.cursor(), Some(2));

        model.set_filter("mp4");
        assert_eq!(locations(&model).len(), 3);
        model.set_filter("missing");
        assert!(model.rows().is_empty());
    }

    #[test]
    fn shuffle_preview_is_a_stable_permutation() {
        let model = ui(&["a", "b", "c", "d"], 0);
        let first = model.shuffle_preview(42);
        assert_eq!(first, model.shuffle_preview(42));
        assert_ne!(first, model.shuffle_preview(7));
        let mut sorted = first.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3]);
        assert_eq!(model.playback_order(), vec![0, 1, 2, 3]);
    }

    #[test]
    fn repeat_cycles_off_all_one_and_matches_playback_session() {
        let names = ["a", "b", "c"];
        let mut model = ui(&names, 0);
        let mut session = PlaybackSession::new(
            names.iter().map(|s| QueueItem::from_location(*s)).collect(),
            0,
            1.0,
            0,
        );
        assert_eq!(model.repeat(), RepeatMode::Off);
        assert_eq!(model.repeat_label(), "Off");
        assert_eq!(model.cycle_repeat(), RepeatMode::All);
        assert_eq!(model.repeat_label(), "All");
        assert_eq!(model.cycle_repeat(), RepeatMode::One);
        assert_eq!(model.cycle_repeat(), RepeatMode::Off);

        for mode in [RepeatMode::Off, RepeatMode::All, RepeatMode::One] {
            model.set_repeat(mode);
            session.set_repeat(mode, 0);
            assert_eq!(model.next_index(), session.next_index());
            assert_eq!(model.prev_index(), session.prev_index());
        }
        model.set_repeat(RepeatMode::All);
        session.set_repeat(RepeatMode::All, 0);
        assert_eq!(model.prev_index(), Some(2));
        model.set_shuffle(true, 42);
        session.set_shuffle(true, 42, 0);
        assert_eq!(model.next_index(), session.next_index());
        assert_eq!(model.playback_order(), session.order());
    }

    #[test]
    fn mutations_keep_current_index_within_bounds() {
        let mut model = ui(&["a", "b", "c"], 2);
        for action in [
            |m: &mut PlaylistUi| {
                m.move_active_to(0);
            },
            |m: &mut PlaylistUi| {
                m.sort(SortMode::Title);
            },
            |m: &mut PlaylistUi| {
                m.dedupe();
            },
            |m: &mut PlaylistUi| {
                m.remove(0);
            },
            |m: &mut PlaylistUi| {
                m.remove_selected();
            },
        ] {
            action(&mut model);
            assert!(model.current_index() < model.len());
            assert!(model.rows().iter().any(|row| row.current));
        }
        assert!(!model.jump_to(99));
        assert!(model.jump_to(0));
        assert_eq!(model.current_index(), 0);
        assert!(!model.jump_to(0));
    }

    #[test]
    fn dedupe_and_sort_preserve_current_identity() {
        let mut model = ui(&["c.mp4", "a.mp4", "b.mp4"], 1);
        model.set_duration(0, 30.0);
        model.set_duration(1, 10.0);
        model.set_duration(2, 20.0);
        model.sort(SortMode::Duration);
        assert_eq!(locations(&model), vec!["a.mp4", "b.mp4", "c.mp4"]);
        assert_eq!(
            model.current_item(),
            Some(&QueueItem::from_location("a.mp4"))
        );

        let mut model = ui(&["a.mp4", "A.MP4", "b.mp4"], 1);
        assert_eq!(model.dedupe(), {
            #[cfg(windows)]
            {
                1
            }
            #[cfg(not(windows))]
            {
                0
            }
        });
        assert!(model.current_index() < model.len());
    }

    #[test]
    fn rows_redact_network_urls_and_mark_missing() {
        let url = "HTTPS://user:secret@example.test/video.mkv?token=abc123#frag";
        let mut model = ui(&[url, "C:\\Media\\song.mp3"], 0);
        model.set_missing(0, true);
        model.set_playing(true);
        let rows = model.rows();
        assert!(!rows[0].location.contains("secret"));
        assert!(!rows[0].location.contains("abc123"));
        assert!(rows[0].location.contains("example.test"));
        assert!(rows[0].location.contains("<redacted>"));
        assert_eq!(rows[0].title, "video.mkv");
        assert!(rows[0].current && rows[0].playing && rows[0].missing);
        assert!(!rows[1].current && !rows[1].playing && !rows[1].missing);
        assert_eq!(rows[0].duration_label, "--:--");

        let other = ui(
            &[
                "magnet:?xt=urn:btih:secret&dn=private",
                "custom://user:hunter2@host.test?token=s3cret",
                "https://user:hunter2@host.test",
            ],
            0,
        );
        for row in other.rows() {
            assert!(!row.location.contains("hunter2"), "{row:?}");
            assert!(!row.location.contains("secret"), "{row:?}");
            assert!(!row.title.contains("hunter2"), "{row:?}");
        }
    }

    #[test]
    fn queue_labels_filter_and_rows_are_bounded() {
        let long = format!("{}.mp4", "x".repeat(MAX_LABEL_BYTES * 2));
        let items: Vec<String> = (0..MAX_ROWS + 10).map(|i| format!("f{i}.mp4")).collect();
        let mut all: Vec<String> = vec![long];
        all.extend(items);
        let mut model = PlaylistUi::new(
            all.iter()
                .map(|s| QueueItem::from_location(s.clone()))
                .collect(),
            MAX_ROWS + 9,
        );
        assert_eq!(model.len(), MAX_ROWS);
        assert_eq!(model.current_index(), MAX_ROWS - 1);
        assert!(model.rows()[0].title.len() <= MAX_LABEL_BYTES);
        assert!(model.rows()[0].location.len() <= MAX_LABEL_BYTES);

        let long_filter = "z".repeat(MAX_LABEL_BYTES * 2);
        model.set_filter(&long_filter);
        assert!(model.filter().len() <= MAX_LABEL_BYTES);
    }

    #[test]
    fn context_actions_explain_why_they_are_disabled() {
        let empty = ui(&[], 0);
        let actions = empty.context_actions();
        assert!(actions
            .iter()
            .filter(|a| a.kind != ActionKind::LoadPlaylist)
            .all(|a| !a.enabled && a.reason.is_some()));
        assert!(actions
            .iter()
            .any(|a| a.kind == ActionKind::LoadPlaylist && a.enabled));

        let mut model = ui(&["a", "b"], 0);
        model.select_index(0, SelectModifiers::default());
        let actions = model.context_actions();
        assert_eq!(actions.len(), ActionKind::ALL.len());
        let reason = |kind| actions.iter().find(|a| a.kind == kind).unwrap().reason;
        assert_eq!(reason(ActionKind::MoveUp), Some("already at the top"));
        assert_eq!(reason(ActionKind::MoveDown), None);
        assert_eq!(reason(ActionKind::ClearExceptCurrent), None);
        assert_eq!(reason(ActionKind::ShufflePreview), None);
        assert!(actions.iter().all(|a| a.enabled == a.reason.is_none()));

        model.select_index(1, SelectModifiers::default());
        let actions = model.context_actions();
        let down = actions
            .iter()
            .find(|a| a.kind == ActionKind::MoveDown)
            .unwrap();
        assert_eq!(down.reason, Some("already at the bottom"));
    }

    #[test]
    fn save_and_load_hooks_only_return_paths() {
        let base = Path::new("C:\\playlists");
        let model = ui(&["a.mp4", "https://user:secret@example.test/v?token=x"], 0);
        let save = model.save_playlist_path(base, "My List").unwrap();
        assert_eq!(save, base.join("My List.m3u8"));
        assert_eq!(
            model.load_playlist_path(base, "My List"),
            Some(save.clone())
        );
        assert!(!save.exists());
        assert!(model.save_playlist_path(base, "  ").is_none());
        assert_eq!(
            model.save_playlist_path(base, "a/b:c").unwrap(),
            base.join("a_b_c.m3u8")
        );

        let entries = model.playlist_entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].location, PathBuf::from("a.mp4"));
        // Export data carries the real URL; display rows never do.
        assert!(entries[1].location.to_string_lossy().contains("token=x"));
    }
}

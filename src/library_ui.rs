//! UI-framework-free library browser state model.
//!
//! The renderer owns GPUI elements, disk I/O, providers and playback. This
//! module owns only navigation, selection, search timing, action availability
//! and detail presentation. All identity is by stable group keys (from
//! `library_group`) or file paths, so a re-sort cannot silently retarget the
//! user's selection.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::library::LibraryItem;
use crate::library_group::{group_items, EpisodeGroup, LibraryGroups, SeasonGroup, SeriesGroup};
use crate::library_search::{search_flat, LibraryFilter, SearchItem, SearchQuery};

/// Default pause between the last keystroke and applying it to the query.
pub const DEFAULT_DEBOUNCE_MS: u64 = 150;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Movies,
    Shows,
    /// Seasons of one series, or every season when reached without a parent.
    Seasons,
    /// Episodes of one season/series, or every episode without a parent.
    Episodes,
    /// One row per indexed file.
    All,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    Root,
    Series(String),
    Season(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Crumb {
    pub label: String,
    pub view: ViewMode,
    pub scope: Scope,
    /// Cursor and selection are restored by key, not by index, so a concurrent
    /// filter or sort change cannot make "back" select a different item.
    pub cursor_key: Option<String>,
    pub selected: Vec<String>,
    pub anchor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    Movie,
    Series,
    Season,
    Episode,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserRow {
    pub key: String,
    pub label: String,
    pub sublabel: Option<String>,
    pub kind: RowKind,
    pub year: Option<u32>,
    /// True when every underlying file is watched.
    pub watched: bool,
    pub file_count: usize,
    pub expandable: bool,
    pub playable: bool,
    /// First file behind the row, used by renderers to resolve artwork.
    pub primary_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SelectModifiers {
    pub control: bool,
    pub shift: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyStep {
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activation {
    Entered { view: ViewMode, label: String },
    Play(Vec<PathBuf>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortMode {
    /// Group order from `library_group` (deterministic file/key order).
    #[default]
    Hierarchy,
    Title,
    Year,
    Recent,
    /// Search relevance, highest first.
    Relevance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ActionKind {
    Play,
    PlayNext,
    MarkWatched,
    MarkUnwatched,
    RefreshMetadata,
    Match,
    RevealInFolder,
    RemoveFromLibrary,
}

impl ActionKind {
    pub const ALL: [Self; 8] = [
        Self::Play,
        Self::PlayNext,
        Self::MarkWatched,
        Self::MarkUnwatched,
        Self::RefreshMetadata,
        Self::Match,
        Self::RevealInFolder,
        Self::RemoveFromLibrary,
    ];
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub kind: ActionKind,
    pub enabled: bool,
    pub reason: Option<&'static str>,
}

impl Action {
    fn enabled(kind: ActionKind) -> Self {
        Self {
            kind,
            enabled: true,
            reason: None,
        }
    }

    fn disabled(kind: ActionKind, reason: &'static str) -> Self {
        Self {
            kind,
            enabled: false,
            reason: Some(reason),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtworkRole {
    Poster,
    Fanart,
    Thumb,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtworkHint {
    pub path: PathBuf,
    pub role: ArtworkRole,
}

impl ArtworkHint {
    /// Role is a hint inferred from the filename; providers may override it.
    pub fn new(path: PathBuf) -> Self {
        let name = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let role = if name.contains("fanart") || name.contains("backdrop") {
            ArtworkRole::Fanart
        } else if name.contains("poster") {
            ArtworkRole::Poster
        } else if name.contains("thumb") || name.contains("screenshot") {
            ArtworkRole::Thumb
        } else {
            ArtworkRole::Other
        };
        Self { path, role }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailState {
    Empty,
    Loading,
    Ready,
    Error(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailPanel {
    pub state: DetailState,
    pub title: String,
    pub year: Option<u32>,
    pub overview: Option<String>,
    pub genres: Vec<String>,
    pub runtime_secs: Option<u64>,
    pub artwork: Vec<ArtworkHint>,
    pub watched: bool,
}

impl DetailPanel {
    pub fn empty() -> Self {
        Self {
            state: DetailState::Empty,
            title: String::new(),
            year: None,
            overview: None,
            genres: Vec::new(),
            runtime_secs: None,
            artwork: Vec::new(),
            watched: false,
        }
    }

    pub fn from_item(item: &LibraryItem, fallback_title: &str, watched: bool) -> Self {
        let meta = &item.metadata;
        let title = meta
            .title
            .as_deref()
            .filter(|title| !title.trim().is_empty())
            .unwrap_or(fallback_title);
        let mut genres = Vec::new();
        for genre in &meta.genres {
            if !genre.trim().is_empty() && !genres.contains(genre) {
                genres.push(genre.clone());
            }
        }
        Self {
            state: DetailState::Ready,
            title: title.to_owned(),
            year: meta.year,
            overview: meta
                .plot
                .as_deref()
                .filter(|plot| !plot.trim().is_empty())
                .map(str::to_owned),
            genres,
            runtime_secs: meta.runtime_secs,
            artwork: meta.artwork.iter().cloned().map(ArtworkHint::new).collect(),
            watched,
        }
    }
}

/// One indexed file plus the caller-owned watch facts the model needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserItem {
    pub item: LibraryItem,
    pub watched: bool,
    pub last_played: Option<u64>,
}

impl BrowserItem {
    pub fn new(item: LibraryItem, watched: bool, last_played: Option<u64>) -> Self {
        Self {
            item,
            watched,
            last_played,
        }
    }
}

#[derive(Debug, Clone)]
struct RowCandidate {
    key: String,
    label: String,
    sublabel: Option<String>,
    kind: RowKind,
    year: Option<u32>,
    paths: Vec<PathBuf>,
}

pub struct LibraryUi {
    items: Vec<BrowserItem>,
    groups: LibraryGroups,
    view: ViewMode,
    scope: Scope,
    crumbs: Vec<Crumb>,
    query: SearchQuery,
    pending_text: Option<String>,
    last_edit_ms: u64,
    debounce_ms: u64,
    sort: SortMode,
    visible: Vec<BrowserRow>,
    /// Item indices behind each visible row, aligned with `visible`.
    row_items: Vec<Vec<usize>>,
    cursor: Option<usize>,
    anchor: Option<String>,
    selected: BTreeSet<String>,
    detail: DetailPanel,
}

impl LibraryUi {
    pub fn new(items: Vec<BrowserItem>) -> Self {
        let groups = group_items(items.iter().map(|entry| entry.item.clone()));
        let mut ui = Self {
            items,
            groups,
            view: ViewMode::Movies,
            scope: Scope::Root,
            crumbs: Vec::new(),
            query: SearchQuery::default(),
            pending_text: None,
            last_edit_ms: 0,
            debounce_ms: DEFAULT_DEBOUNCE_MS,
            sort: SortMode::Hierarchy,
            visible: Vec::new(),
            row_items: Vec::new(),
            cursor: None,
            anchor: None,
            selected: BTreeSet::new(),
            detail: DetailPanel::empty(),
        };
        ui.rebuild();
        ui
    }

    pub fn view(&self) -> ViewMode {
        self.view
    }

    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    pub fn visible_rows(&self) -> &[BrowserRow] {
        &self.visible
    }

    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }

    pub fn selected_keys(&self) -> &BTreeSet<String> {
        &self.selected
    }

    pub fn breadcrumbs(&self) -> &[Crumb] {
        &self.crumbs
    }

    pub fn detail(&self) -> &DetailPanel {
        &self.detail
    }

    pub fn sort(&self) -> SortMode {
        self.sort
    }

    pub fn filter(&self) -> LibraryFilter {
        self.query.filter
    }

    pub fn groups(&self) -> &LibraryGroups {
        &self.groups
    }

    /// Replace the host snapshot without losing the current query, navigation,
    /// cursor key or selection. Rebuild restores those by stable row key.
    pub fn set_items(&mut self, items: Vec<BrowserItem>) {
        self.items = items;
        self.groups = group_items(self.items.iter().map(|entry| entry.item.clone()));
        self.rebuild();
    }

    /// Replace host-provided grouping without replacing items or watch state.
    pub fn set_groups(&mut self, groups: LibraryGroups) {
        self.groups = groups;
        self.rebuild();
    }
    pub fn committed_search_text(&self) -> &str {
        &self.query.text
    }

    pub fn pending_search_text(&self) -> Option<&str> {
        self.pending_text.as_deref()
    }

    pub fn set_debounce_ms(&mut self, debounce_ms: u64) {
        self.debounce_ms = debounce_ms;
    }

    pub fn set_view(&mut self, view: ViewMode) {
        if self.view == view && self.scope == Scope::Root && self.crumbs.is_empty() {
            return;
        }
        self.view = view;
        self.scope = Scope::Root;
        self.crumbs.clear();
        self.cursor = None;
        self.selected.clear();
        self.anchor = None;
        self.rebuild();
    }

    pub fn set_cursor(&mut self, index: usize) -> bool {
        if index >= self.visible.len() {
            return false;
        }
        let changed = self.cursor != Some(index);
        self.cursor = Some(index);
        if changed {
            self.refresh_detail();
        }
        changed
    }

    /// Move the cursor without changing selection. `page_size` is the number
    /// of rows one PageUp/PageDown covers (the renderer knows the viewport).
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
        if changed {
            self.refresh_detail();
        }
        changed
    }

    pub fn select_current(&mut self, modifiers: SelectModifiers) {
        let Some(index) = self.cursor else {
            return;
        };
        let key = self.visible[index].key.clone();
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
                .and_then(|anchor| self.visible.iter().position(|row| &row.key == anchor))
                .unwrap_or(index);
            let (low, high) = (from.min(index), from.max(index));
            for row in &self.visible[low..=high] {
                self.selected.insert(row.key.clone());
            }
        } else {
            self.selected.clear();
            self.selected.insert(key.clone());
            self.anchor = Some(key);
        }
        self.refresh_detail();
    }

    pub fn clear_selection(&mut self) {
        self.selected.clear();
        self.anchor = None;
        self.refresh_detail();
    }

    /// Enter a series/season, or play the current item's files.
    pub fn activate(&mut self) -> Option<Activation> {
        let index = self.cursor?;
        let row = self.visible[index].clone();
        if !row.expandable {
            return Some(Activation::Play(self.paths_for_row(index)));
        }
        let crumb = Crumb {
            label: row.label.clone(),
            view: self.view,
            scope: self.scope.clone(),
            cursor_key: Some(row.key.clone()),
            selected: self.selected.iter().cloned().collect(),
            anchor: self.anchor.clone(),
        };
        self.crumbs.push(crumb);
        match row.kind {
            RowKind::Series => {
                self.view = ViewMode::Seasons;
                self.scope = Scope::Series(row.key.clone());
            }
            RowKind::Season => {
                self.view = ViewMode::Episodes;
                self.scope = Scope::Season(row.key.clone());
            }
            _ => return None,
        }
        self.cursor = None;
        self.selected.clear();
        self.anchor = None;
        self.rebuild();
        Some(Activation::Entered {
            view: self.view,
            label: row.label,
        })
    }

    pub fn back(&mut self) -> bool {
        let Some(crumb) = self.crumbs.pop() else {
            return false;
        };
        self.view = crumb.view;
        self.scope = crumb.scope;
        self.cursor = None;
        self.selected.clear();
        self.anchor = None;
        self.rebuild();
        self.selected = crumb
            .selected
            .into_iter()
            .filter(|key| self.visible.iter().any(|row| &row.key == key))
            .collect();
        self.anchor = crumb.anchor.filter(|key| self.selected.contains(key));
        self.cursor = crumb
            .cursor_key
            .as_ref()
            .and_then(|key| self.visible.iter().position(|row| &row.key == key))
            .or_else(|| {
                self.visible
                    .iter()
                    .position(|row| self.selected.contains(&row.key))
            })
            .or_else(|| (!self.visible.is_empty()).then_some(0));
        self.refresh_detail();
        true
    }

    /// Record typed text. `now_ms` is injected by the caller (no clock here);
    /// the query only changes when `tick` sees the debounce window elapse.
    pub fn set_search_text(&mut self, text: impl Into<String>, now_ms: u64) {
        self.pending_text = Some(text.into());
        self.last_edit_ms = now_ms;
    }

    pub fn tick(&mut self, now_ms: u64) -> bool {
        let Some(pending) = self.pending_text.clone() else {
            return false;
        };
        if now_ms.saturating_sub(self.last_edit_ms) < self.debounce_ms {
            return false;
        }
        self.commit_pending_search(pending);
        true
    }

    /// Apply the latest draft immediately, used when Enter leaves search.
    pub fn flush_search(&mut self) -> bool {
        let Some(pending) = self.pending_text.take() else {
            return false;
        };
        self.commit_pending_search(pending);
        true
    }

    fn commit_pending_search(&mut self, pending: String) {
        self.pending_text = None;
        self.query.text = pending;
        self.reset_selection();
        self.rebuild();
    }

    pub fn set_filter(&mut self, filter: LibraryFilter) {
        if self.query.filter == filter {
            return;
        }
        self.query.filter = filter;
        self.reset_selection();
        self.rebuild();
    }

    pub fn set_year_range(&mut self, from: Option<u32>, to: Option<u32>) {
        if self.query.year_from == from && self.query.year_to == to {
            return;
        }
        self.query.year_from = from;
        self.query.year_to = to;
        self.reset_selection();
        self.rebuild();
    }

    pub fn set_sort(&mut self, sort: SortMode) {
        if self.sort == sort {
            return;
        }
        self.sort = sort;
        self.reset_selection();
        self.rebuild();
    }

    fn reset_selection(&mut self) {
        self.selected.clear();
        self.anchor = None;
    }

    /// File paths behind the current selection, in visible-row order.
    pub fn selected_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for index in self.selected_indices() {
            for path in self.paths_for_row(index) {
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }
        paths
    }

    pub fn context_actions(&self) -> Vec<Action> {
        let indices = self.selected_indices();
        if indices.is_empty() {
            return ActionKind::ALL
                .iter()
                .copied()
                .map(|kind| Action::disabled(kind, "select an item first"))
                .collect();
        }
        let paths = self.selected_paths();
        let any_watched = indices.iter().any(|&index| {
            self.row_items[index]
                .iter()
                .any(|&item| self.items[item].watched)
        });
        let any_unwatched = indices.iter().any(|&index| {
            self.row_items[index]
                .iter()
                .any(|&item| !self.items[item].watched)
        });
        let single_row = indices.len() == 1;
        let single_file = single_row && self.row_items[indices[0]].len() == 1;
        let matchable = single_file
            && matches!(
                self.visible[indices[0]].kind,
                RowKind::Movie | RowKind::Episode | RowKind::File
            );
        let playable = !paths.is_empty();
        let disabled = if playable {
            None
        } else {
            Some("selection has no playable files")
        };
        vec![
            match disabled {
                None => Action::enabled(ActionKind::Play),
                Some(reason) => Action::disabled(ActionKind::Play, reason),
            },
            match disabled {
                None => Action::enabled(ActionKind::PlayNext),
                Some(reason) => Action::disabled(ActionKind::PlayNext, reason),
            },
            if any_unwatched {
                Action::enabled(ActionKind::MarkWatched)
            } else {
                Action::disabled(ActionKind::MarkWatched, "already watched")
            },
            if any_watched {
                Action::enabled(ActionKind::MarkUnwatched)
            } else {
                Action::disabled(ActionKind::MarkUnwatched, "not watched")
            },
            Action::disabled(
                ActionKind::RefreshMetadata,
                "metadata providers are not connected",
            ),
            if matchable {
                Action::disabled(ActionKind::Match, "metadata providers are not connected")
            } else {
                Action::disabled(ActionKind::Match, "select one movie or episode file")
            },
            if single_file {
                Action::enabled(ActionKind::RevealInFolder)
            } else {
                Action::disabled(ActionKind::RevealInFolder, "select one file")
            },
            if playable {
                Action::enabled(ActionKind::RemoveFromLibrary)
            } else {
                Action::disabled(ActionKind::RemoveFromLibrary, "no item to remove")
            },
        ]
    }

    /// Apply a watch-state change to all files behind the selection.
    pub fn mark_selected_watched(&mut self, watched: bool) {
        let items: Vec<usize> = self
            .selected_indices()
            .iter()
            .flat_map(|&row| self.row_items[row].iter().copied())
            .collect();
        for index in items {
            self.items[index].watched = watched;
        }
        self.reset_selection();
        self.rebuild();
    }

    /// Drop all files behind the selection from the in-memory snapshot.
    pub fn remove_selected(&mut self) {
        let mut items: Vec<usize> = self
            .selected_indices()
            .iter()
            .flat_map(|&row| self.row_items[row].iter().copied())
            .collect();
        items.sort_unstable();
        items.dedup();
        for index in items.into_iter().rev() {
            self.items.remove(index);
        }
        self.groups = group_items(self.items.iter().map(|entry| entry.item.clone()));
        self.reset_selection();
        self.cursor = None;
        self.rebuild();
    }

    // Loading/error detail is owned by the renderer (no DB or provider here).
    pub fn set_detail_loading(&mut self) {
        self.detail.state = DetailState::Loading;
    }

    pub fn set_detail_error(&mut self, reason: &'static str) {
        self.detail.state = DetailState::Error(reason);
    }

    pub fn clear_detail(&mut self) {
        self.detail = DetailPanel::empty();
    }

    fn selected_indices(&self) -> Vec<usize> {
        self.visible
            .iter()
            .enumerate()
            .filter_map(|(index, row)| self.selected.contains(&row.key).then_some(index))
            .collect()
    }

    fn paths_for_row(&self, index: usize) -> Vec<PathBuf> {
        self.row_items[index]
            .iter()
            .map(|&item| self.items[item].item.path.clone())
            .collect()
    }

    fn refresh_detail(&mut self) {
        let index = self
            .cursor
            .or_else(|| self.selected_indices().first().copied());
        let Some(index) = index else {
            self.detail = DetailPanel::empty();
            return;
        };
        let Some(&item_index) = self.row_items[index].first() else {
            self.detail = DetailPanel::empty();
            return;
        };
        let title = self.visible[index].label.clone();
        let watched = self.visible[index].watched;
        self.detail = DetailPanel::from_item(&self.items[item_index].item, &title, watched);
    }

    fn rebuild(&mut self) {
        let cursor_key = self
            .cursor
            .and_then(|index| self.visible.get(index))
            .map(|row| row.key.clone());
        let (rows, sources) = self.build_rows();
        self.visible = rows;
        self.row_items = sources;
        self.selected
            .retain(|key| self.visible.iter().any(|row| &row.key == key));
        if !self
            .anchor
            .as_ref()
            .is_some_and(|key| self.selected.contains(key))
        {
            self.anchor = None;
        }
        self.cursor = cursor_key
            .and_then(|key| self.visible.iter().position(|row| row.key == key))
            .or_else(|| (!self.visible.is_empty()).then_some(0));
        self.refresh_detail();
    }

    fn build_rows(&self) -> (Vec<BrowserRow>, Vec<Vec<usize>>) {
        let mut by_path: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
        for (index, entry) in self.items.iter().enumerate() {
            by_path
                .entry(entry.item.path.clone())
                .or_default()
                .push(index);
        }
        let search_items: Vec<SearchItem> = self
            .items
            .iter()
            .map(|entry| SearchItem::from_library(&entry.item, entry.watched, entry.last_played))
            .collect();
        let mut relevance: BTreeMap<PathBuf, u32> = BTreeMap::new();
        for hit in search_flat(&search_items, &self.query) {
            let score = relevance.entry(hit.item.path.clone()).or_insert(0);
            *score = (*score).max(hit.relevance);
        }

        let mut candidates = Vec::new();
        match self.view {
            ViewMode::Movies => {
                for movie in &self.groups.movies {
                    candidates.push(RowCandidate {
                        key: movie.key.clone(),
                        label: movie.title.clone(),
                        sublabel: movie.year.map(|year| year.to_string()),
                        kind: RowKind::Movie,
                        year: movie.year,
                        paths: paths_of(&movie.items),
                    });
                }
            }
            ViewMode::Shows => {
                for series in &self.groups.series {
                    let mut paths = Vec::new();
                    for season in &series.seasons {
                        paths.extend(paths_of_season(season));
                    }
                    candidates.push(RowCandidate {
                        key: series.key.clone(),
                        label: series.title.clone(),
                        sublabel: Some(format!(
                            "{} episodes",
                            series
                                .seasons()
                                .iter()
                                .flat_map(|season| season.episodes().iter())
                                .count()
                        )),
                        kind: RowKind::Series,
                        year: None,
                        paths,
                    });
                }
            }
            ViewMode::Seasons => {
                let seasons: Vec<(&SeriesGroup, &SeasonGroup)> = match &self.scope {
                    Scope::Series(key) => self
                        .groups
                        .series
                        .iter()
                        .filter(|series| &series.key == key)
                        .flat_map(|series| {
                            series.seasons.iter().map(move |season| (series, season))
                        })
                        .collect(),
                    _ => self
                        .groups
                        .series
                        .iter()
                        .flat_map(|series| {
                            series.seasons.iter().map(move |season| (series, season))
                        })
                        .collect(),
                };
                for (series, season) in seasons {
                    candidates.push(RowCandidate {
                        key: season.key.clone(),
                        label: season_label(season.number),
                        sublabel: Some(series.title.clone()),
                        kind: RowKind::Season,
                        year: None,
                        paths: paths_of_season(season),
                    });
                }
            }
            ViewMode::Episodes => {
                let episodes: Vec<(&SeasonGroup, &EpisodeGroup)> = match &self.scope {
                    Scope::Season(key) => self
                        .groups
                        .series
                        .iter()
                        .flat_map(|series| series.seasons().iter())
                        .filter(move |season| &season.key == key)
                        .flat_map(|season| {
                            season
                                .episodes()
                                .iter()
                                .map(move |episode| (season, episode))
                        })
                        .collect(),
                    Scope::Series(key) => self
                        .groups
                        .series
                        .iter()
                        .filter(|series| &series.key == key)
                        .flat_map(|series| series.seasons().iter())
                        .flat_map(|season| {
                            season
                                .episodes()
                                .iter()
                                .map(move |episode| (season, episode))
                        })
                        .collect(),
                    Scope::Root => self
                        .groups
                        .series
                        .iter()
                        .flat_map(|series| series.seasons().iter())
                        .flat_map(|season| {
                            season
                                .episodes()
                                .iter()
                                .map(move |episode| (season, episode))
                        })
                        .collect(),
                };
                for (season, episode) in episodes {
                    let suffix = episode
                        .number
                        .map(|number| format!("E{number:02} "))
                        .unwrap_or_default();
                    let label = episode
                        .title
                        .as_deref()
                        .map(|title| format!("{suffix}{title}"))
                        .unwrap_or_else(|| format!("{suffix}Episode"));
                    candidates.push(RowCandidate {
                        key: episode.key.clone(),
                        label,
                        sublabel: Some(season_label(season.number)),
                        kind: RowKind::Episode,
                        year: None,
                        paths: paths_of(&episode.items),
                    });
                }
            }
            ViewMode::All => {
                for entry in &self.items {
                    let title = entry
                        .item
                        .metadata
                        .title
                        .as_deref()
                        .filter(|title| !title.trim().is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            entry
                                .item
                                .path
                                .file_stem()
                                .map(|stem| stem.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        });
                    candidates.push(RowCandidate {
                        key: format!("file:{}", entry.item.path.display()),
                        label: title,
                        sublabel: entry.item.metadata.year.map(|year| year.to_string()),
                        kind: RowKind::File,
                        year: entry.item.metadata.year,
                        paths: vec![entry.item.path.clone()],
                    });
                }
            }
        }

        let mut rows = Vec::new();
        let mut sources = Vec::new();
        for candidate in candidates {
            let matched: Vec<usize> = candidate
                .paths
                .iter()
                .flat_map(|path| by_path.get(path).into_iter().flatten().copied())
                .filter(|index| relevance.contains_key(&self.items[*index].item.path))
                .collect();
            if matched.is_empty() {
                continue;
            }
            let watched = matched.iter().all(|&index| self.items[index].watched);
            let year = candidate
                .year
                .or_else(|| self.items[matched[0]].item.metadata.year);
            rows.push(BrowserRow {
                key: candidate.key,
                label: candidate.label,
                sublabel: candidate.sublabel,
                kind: candidate.kind,
                year,
                watched,
                file_count: matched.len(),
                expandable: matches!(candidate.kind, RowKind::Series | RowKind::Season),
                playable: matches!(
                    candidate.kind,
                    RowKind::Movie | RowKind::Episode | RowKind::File
                ),
                primary_path: candidate.paths.first().cloned(),
            });
            sources.push(matched);
        }

        let mut order: Vec<usize> = (0..rows.len()).collect();
        order.sort_by(|&left, &right| self.compare_rows(left, right, &rows, &sources, &relevance));
        let rows: Vec<BrowserRow> = order.iter().map(|&index| rows[index].clone()).collect();
        let sources: Vec<Vec<usize>> = order.iter().map(|&index| sources[index].clone()).collect();
        (rows, sources)
    }

    fn compare_rows(
        &self,
        left: usize,
        right: usize,
        rows: &[BrowserRow],
        sources: &[Vec<usize>],
        relevance: &BTreeMap<PathBuf, u32>,
    ) -> Ordering {
        let tie = || rows[left].key.cmp(&rows[right].key);
        match self.sort {
            SortMode::Hierarchy => Ordering::Equal,
            SortMode::Title => rows[left]
                .label
                .to_lowercase()
                .cmp(&rows[right].label.to_lowercase())
                .then_with(tie),
            SortMode::Year => rows[left]
                .year
                .unwrap_or(u32::MAX)
                .cmp(&rows[right].year.unwrap_or(u32::MAX))
                .then_with(tie),
            SortMode::Recent => {
                let latest = |index: usize| {
                    sources[index]
                        .iter()
                        .filter_map(|&item| self.items[item].last_played)
                        .max()
                        .unwrap_or(0)
                };
                latest(right).cmp(&latest(left)).then_with(tie)
            }
            SortMode::Relevance => {
                let best = |index: usize| {
                    sources[index]
                        .iter()
                        .filter_map(|&item| relevance.get(&self.items[item].item.path).copied())
                        .max()
                        .unwrap_or(0)
                };
                best(right).cmp(&best(left)).then_with(tie)
            }
        }
    }
}

fn paths_of(items: &[LibraryItem]) -> Vec<PathBuf> {
    items.iter().map(|item| item.path.clone()).collect()
}

fn paths_of_season(season: &SeasonGroup) -> Vec<PathBuf> {
    season
        .episodes()
        .iter()
        .flat_map(|episode| paths_of(&episode.items))
        .collect()
}

fn season_label(number: Option<u32>) -> String {
    number
        .map(|number| format!("Season {number}"))
        .unwrap_or_else(|| "Season ?".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{LocalMetadata, MediaKind};

    fn movie(path: &str, title: &str, year: Option<u32>) -> BrowserItem {
        BrowserItem::new(
            LibraryItem {
                path: PathBuf::from(path),
                kind: MediaKind::Movie,
                metadata: LocalMetadata {
                    title: Some(title.to_owned()),
                    year,
                    plot: Some(format!("Plot of {title}.")),
                    genres: vec!["Drama".into()],
                    runtime_secs: Some(6_000),
                    artwork: vec![
                        PathBuf::from(format!("{path}.poster.jpg")),
                        PathBuf::from(format!("{path}.fanart.jpg")),
                    ],
                    ..Default::default()
                },
                metadata_issue: None,
                sidecars: Default::default(),
            },
            false,
            None,
        )
    }

    fn episode(path: &str, show: &str, season: u32, number: u32, title: &str) -> BrowserItem {
        BrowserItem::new(
            LibraryItem {
                path: PathBuf::from(path),
                kind: MediaKind::Episode,
                metadata: LocalMetadata {
                    title: Some(title.to_owned()),
                    show_title: Some(show.to_owned()),
                    season: Some(season),
                    episode: Some(number),
                    ..Default::default()
                },
                metadata_issue: None,
                sidecars: Default::default(),
            },
            false,
            None,
        )
    }

    fn other(path: &str) -> BrowserItem {
        BrowserItem::new(
            LibraryItem {
                path: PathBuf::from(path),
                kind: MediaKind::Other,
                metadata: LocalMetadata::default(),
                metadata_issue: None,
                sidecars: Default::default(),
            },
            false,
            None,
        )
    }

    fn labels(ui: &LibraryUi) -> Vec<&str> {
        ui.visible_rows()
            .iter()
            .map(|row| row.label.as_str())
            .collect()
    }

    #[test]
    fn empty_library_has_no_rows_and_no_actions() {
        let mut ui = LibraryUi::new(Vec::new());
        assert!(ui.visible_rows().is_empty());
        assert_eq!(ui.cursor(), None);
        assert_eq!(ui.detail().state, DetailState::Empty);
        assert!(ui
            .context_actions()
            .iter()
            .all(|action| !action.enabled && action.reason == Some("select an item first")));
        assert!(!ui.move_cursor(KeyStep::Down, 5));
        assert_eq!(ui.activate(), None);
        assert!(!ui.back());
    }

    #[test]
    fn navigation_clamps_and_activation_plays_movies() {
        let mut ui = LibraryUi::new(vec![
            movie("C:/lib/Arrival.mkv", "Arrival", Some(2016)),
            movie("C:/lib/Blade.mkv", "Blade Runner", Some(1982)),
            movie("C:/lib/Zeta.mkv", "Zeta", None),
        ]);
        assert_eq!(labels(&ui), vec!["Arrival", "Blade Runner", "Zeta"]);
        assert_eq!(ui.cursor(), Some(0));
        assert!(ui.move_cursor(KeyStep::Down, 2));
        assert_eq!(ui.cursor(), Some(1));
        assert!(ui.move_cursor(KeyStep::PageDown, 2));
        assert_eq!(ui.cursor(), Some(2));
        assert!(!ui.move_cursor(KeyStep::Down, 2));
        assert_eq!(ui.cursor(), Some(2));
        ui.move_cursor(KeyStep::Home, 2);
        assert_eq!(ui.cursor(), Some(0));
        ui.move_cursor(KeyStep::PageUp, 2);
        assert_eq!(ui.cursor(), Some(0));
        ui.move_cursor(KeyStep::End, 2);
        assert_eq!(ui.cursor(), Some(2));

        let activation = ui.activate().unwrap();
        assert_eq!(
            activation,
            Activation::Play(vec![PathBuf::from("C:/lib/Zeta.mkv")])
        );
    }

    #[test]
    fn ctrl_and_shift_selection_ranges_over_visible_rows() {
        let mut ui = LibraryUi::new(vec![
            movie("C:/lib/A.mkv", "A", None),
            movie("C:/lib/B.mkv", "B", None),
            movie("C:/lib/C.mkv", "C", None),
            movie("C:/lib/D.mkv", "D", None),
            movie("C:/lib/E.mkv", "E", None),
        ]);
        ui.move_cursor(KeyStep::End, 2);
        ui.move_cursor(KeyStep::Home, 2);
        ui.select_current(SelectModifiers::default());
        ui.move_cursor(KeyStep::Down, 2);
        ui.move_cursor(KeyStep::Down, 2);
        ui.select_current(SelectModifiers {
            control: true,
            shift: false,
        });
        assert_eq!(ui.selected_keys().len(), 2);
        ui.move_cursor(KeyStep::Down, 2);
        ui.move_cursor(KeyStep::Down, 2);
        ui.select_current(SelectModifiers {
            control: false,
            shift: true,
        });
        // Shift replaces the non-ctrl selection with the anchor..cursor range.
        let keys: Vec<&str> = ui
            .selected_keys()
            .iter()
            .map(|key| key.strip_prefix("movie:").unwrap_or(key))
            .collect();
        assert_eq!(keys, vec!["c:?", "d:?", "e:?"]);
        assert_eq!(ui.selected_paths().len(), 3);
        ui.select_current(SelectModifiers {
            control: true,
            shift: false,
        });
        assert_eq!(ui.selected_keys().len(), 2);
        ui.clear_selection();
        assert!(ui.selected_keys().is_empty());
    }

    #[test]
    fn filter_sort_and_year_changes_reset_selection_safely() {
        let mut ui = LibraryUi::new(vec![
            movie("C:/lib/A.mkv", "Arrival", Some(2016)),
            movie("C:/lib/B.mkv", "Blade Runner", Some(1982)),
            movie("C:/lib/C.mkv", "Café", Some(2001)),
        ]);
        ui.select_current(SelectModifiers::default());
        assert_eq!(ui.selected_keys().len(), 1);

        ui.set_filter(LibraryFilter::Movies);
        assert_eq!(ui.filter(), LibraryFilter::Movies);
        assert!(ui.selected_keys().is_empty());
        assert_eq!(ui.cursor(), Some(0));

        ui.select_current(SelectModifiers::default());
        ui.set_sort(SortMode::Title);
        assert!(ui.selected_keys().is_empty());
        assert!(ui
            .cursor()
            .is_some_and(|index| index < ui.visible_rows().len()));

        ui.select_current(SelectModifiers::default());
        ui.set_year_range(Some(2000), Some(2010));
        assert!(ui.selected_keys().is_empty());
        assert_eq!(labels(&ui), vec!["Café"]);
        assert_eq!(ui.cursor(), Some(0));

        ui.set_filter(LibraryFilter::Unwatched);
        assert_eq!(labels(&ui), vec!["Café"]);
    }

    #[test]
    fn breadcrumbs_restore_selection_and_cursor_by_key() {
        let mut ui = LibraryUi::new(vec![
            episode("C:/lib/Severance/S01E01.mkv", "Severance", 1, 1, "Pilot"),
            episode("C:/lib/Severance/S02E01.mkv", "Severance", 2, 1, "Second"),
            episode("C:/lib/Expanse/S01E01.mkv", "The Expanse", 1, 1, "Dulcinea"),
        ]);
        ui.set_view(ViewMode::Shows);
        assert_eq!(labels(&ui), vec!["Severance", "The Expanse"]);
        ui.move_cursor(KeyStep::Down, 2);
        ui.select_current(SelectModifiers::default());
        let selected_key = ui.selected_keys().iter().next().unwrap().clone();
        let detail_before = ui.detail().title.clone();

        assert_eq!(
            ui.activate(),
            Some(Activation::Entered {
                view: ViewMode::Seasons,
                label: "The Expanse".to_owned(),
            })
        );
        assert_eq!(ui.view(), ViewMode::Seasons);
        assert_eq!(ui.breadcrumbs().len(), 1);
        assert_eq!(labels(&ui), vec!["Season 1"]);
        assert_eq!(
            ui.activate(),
            Some(Activation::Entered {
                view: ViewMode::Episodes,
                label: "Season 1".to_owned(),
            })
        );
        assert_eq!(labels(&ui), vec!["E01 Dulcinea"]);
        assert_eq!(
            ui.activate(),
            Some(Activation::Play(vec![PathBuf::from(
                "C:/lib/Expanse/S01E01.mkv"
            )]))
        );
        assert!(ui.back());
        assert_eq!(ui.view(), ViewMode::Seasons);
        assert!(ui.back());
        assert_eq!(ui.view(), ViewMode::Shows);
        assert_eq!(ui.breadcrumbs().len(), 0);
        assert!(ui.selected_keys().contains(&selected_key));
        assert_eq!(ui.detail().title, detail_before);
        assert!(!ui.back());
    }

    #[test]
    fn breadcrumb_restoration_survives_a_sort_change() {
        let mut ui = LibraryUi::new(vec![
            episode("C:/lib/ShowA/S01E01.mkv", "Show A", 1, 1, "One"),
            episode("C:/lib/ShowZ/S01E01.mkv", "Show Z", 1, 1, "Two"),
        ]);
        ui.set_view(ViewMode::Shows);
        ui.select_current(SelectModifiers::default());
        assert!(matches!(ui.activate(), Some(Activation::Entered { .. })));
        ui.set_sort(SortMode::Title);
        assert!(ui.back());
        assert_eq!(ui.selected_keys().len(), 1);
        assert_eq!(ui.cursor(), Some(0));
    }

    #[test]
    fn context_actions_report_disabled_reasons() {
        let mut ui = LibraryUi::new(vec![
            movie("C:/lib/A.mkv", "Arrival", Some(2016)),
            episode("C:/lib/Show/S01E01.mkv", "Show", 1, 1, "Pilot"),
            episode("C:/lib/Show/S01E02.mkv", "Show", 1, 2, "Second"),
        ]);
        let by_kind = |ui: &LibraryUi| -> BTreeMap<ActionKind, Action> {
            ui.context_actions()
                .into_iter()
                .map(|action| (action.kind, action))
                .collect()
        };
        let actions = by_kind(&ui);
        assert!(!actions[&ActionKind::Play].enabled);

        ui.select_current(SelectModifiers::default());
        let actions = by_kind(&ui);
        assert!(actions[&ActionKind::Play].enabled);
        assert!(!actions[&ActionKind::RefreshMetadata].enabled);
        assert!(!actions[&ActionKind::Match].enabled);
        assert_eq!(
            actions[&ActionKind::Match].reason,
            Some("metadata providers are not connected")
        );
        assert!(actions[&ActionKind::RevealInFolder].enabled);
        assert!(actions[&ActionKind::MarkWatched].enabled);
        assert!(!actions[&ActionKind::MarkUnwatched].enabled);
        assert_eq!(
            actions[&ActionKind::MarkUnwatched].reason,
            Some("not watched")
        );

        ui.mark_selected_watched(true);
        ui.move_cursor(KeyStep::Home, 2);
        ui.select_current(SelectModifiers::default());
        let actions = by_kind(&ui);
        assert!(!actions[&ActionKind::MarkWatched].enabled);
        assert_eq!(
            actions[&ActionKind::MarkWatched].reason,
            Some("already watched")
        );
        assert!(actions[&ActionKind::MarkUnwatched].enabled);

        ui.set_view(ViewMode::Shows);
        ui.select_current(SelectModifiers::default());
        ui.move_cursor(KeyStep::Down, 2);
        ui.select_current(SelectModifiers::default());
        let actions = by_kind(&ui);
        assert!(!actions[&ActionKind::RevealInFolder].enabled);
        assert_eq!(
            actions[&ActionKind::RevealInFolder].reason,
            Some("select one file")
        );
    }

    #[test]
    fn search_text_is_debounced_by_injected_timestamps() {
        let mut ui = LibraryUi::new(vec![
            movie("C:/lib/Arrival.mkv", "Arrival", Some(2016)),
            movie("C:/lib/Blade.mkv", "Blade Runner", Some(1982)),
        ]);
        ui.set_debounce_ms(100);
        ui.set_search_text("arrival", 100);
        assert_eq!(ui.committed_search_text(), "");
        assert_eq!(ui.pending_search_text(), Some("arrival"));
        assert!(!ui.tick(150));
        assert_eq!(ui.committed_search_text(), "");
        assert!(ui.tick(200));
        assert_eq!(ui.committed_search_text(), "arrival");
        assert_eq!(labels(&ui), vec!["Arrival"]);
        assert!(!ui.tick(500));

        ui.select_current(SelectModifiers::default());
        ui.set_search_text("blade", 1_000);
        ui.set_search_text("runner", 1_050);
        assert!(!ui.tick(1_100));
        assert!(ui.tick(1_151));
        assert_eq!(ui.committed_search_text(), "runner");
        assert_eq!(labels(&ui), vec!["Blade Runner"]);
        assert!(ui.selected_keys().is_empty());
    }

    #[test]
    fn all_view_rows_play_files_and_detail_states_are_explicit() {
        let mut ui = LibraryUi::new(vec![
            movie("C:/lib/A.mkv", "Arrival", Some(2016)),
            other("C:/lib/clip.mkv"),
        ]);
        ui.set_view(ViewMode::All);
        assert_eq!(ui.visible_rows().len(), 2);
        assert!(ui
            .visible_rows()
            .iter()
            .any(|row| row.kind == RowKind::File));
        ui.select_current(SelectModifiers::default());

        let detail = ui.detail().clone();
        assert_eq!(detail.state, DetailState::Ready);
        assert_eq!(detail.title, "Arrival");
        assert_eq!(detail.year, Some(2016));
        assert_eq!(detail.overview.as_deref(), Some("Plot of Arrival."));
        assert_eq!(detail.genres, vec!["Drama"]);
        assert_eq!(detail.runtime_secs, Some(6_000));
        assert_eq!(
            detail
                .artwork
                .iter()
                .map(|hint| hint.role)
                .collect::<Vec<_>>(),
            vec![ArtworkRole::Poster, ArtworkRole::Fanart]
        );

        ui.set_detail_loading();
        assert_eq!(ui.detail().state, DetailState::Loading);
        ui.set_detail_error("provider unavailable");
        assert_eq!(
            ui.detail().state,
            DetailState::Error("provider unavailable")
        );
        ui.clear_detail();
        assert_eq!(ui.detail().state, DetailState::Empty);
    }

    #[test]
    fn removing_and_marking_watched_updates_visible_rows() {
        let mut ui = LibraryUi::new(vec![
            movie("C:/lib/A.mkv", "Arrival", Some(2016)),
            movie("C:/lib/B.mkv", "Blade Runner", Some(1982)),
        ]);
        ui.select_current(SelectModifiers::default());
        ui.mark_selected_watched(true);
        assert!(ui.visible_rows()[0].watched);
        ui.set_filter(LibraryFilter::Unwatched);
        assert_eq!(labels(&ui), vec!["Blade Runner"]);
        ui.select_current(SelectModifiers::default());
        ui.remove_selected();
        assert_eq!(ui.visible_rows().len(), 0);
        assert_eq!(ui.detail().state, DetailState::Empty);
    }
}

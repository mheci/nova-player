//! UI-free watch-state and continue-watching model.
//!
//! Turns DB [`WatchState`], per-file Settings resume maps and a session
//! [`QueueSnapshot`] into display rows, ordered lists and update plans. Every
//! decision is pure: the caller supplies the clock, executes the plans against
//! [`crate::library_db::LibraryDb`] / [`crate::settings::Settings`] and owns all
//! playback. Nothing here writes to the database, mutates Settings or starts
//! playback.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::library::MediaKind;
use crate::library_db::WatchState;
use crate::playlist_io::QueueSnapshot;

/// From this fraction of the runtime onward an item counts as finished.
pub const FINISHED_PERCENT: f64 = 95.0;
/// Or this many seconds before the end, for longer items.
pub const FINISHED_TAIL_SECS: f64 = 30.0;
/// Default cap for recent, most-played and continue-watching lists.
pub const DEFAULT_LIST_CAP: usize = 24;
const DEFAULT_PAGE_SIZE: usize = 10;
const UNKNOWN_LABEL: &str = "—";

/// Show / season / episode labelling for a row. Kept separate from the item
/// title so a movie row can carry no context at all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeriesContext {
    pub show_title: Option<String>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub episode_title: Option<String>,
}

impl SeriesContext {
    /// Display string such as `Severance · S02E03 · Who Is Alive?`.
    pub fn label(&self) -> String {
        let code = match (self.season, self.episode) {
            (Some(season), Some(episode)) => format!("S{season:02}E{episode:02}"),
            (Some(season), None) => format!("S{season:02}"),
            (None, Some(episode)) => format!("E{episode:02}"),
            (None, None) => String::new(),
        };
        let mut parts: Vec<&str> = Vec::new();
        if let Some(show) = self.show_title.as_deref().filter(|s| !s.trim().is_empty()) {
            parts.push(show);
        }
        if !code.is_empty() {
            parts.push(&code);
        }
        if let Some(title) = self
            .episode_title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            parts.push(title);
        }
        parts.join(" · ")
    }
}

/// Percent watched, clamped to `0..=100`; `0` when the runtime is unknown.
pub fn percent(position: f64, duration: Option<f64>) -> u8 {
    match duration {
        Some(duration) if duration > 0.0 && position.is_finite() => {
            (position / duration * 100.0).clamp(0.0, 100.0).round() as u8
        }
        _ => 0,
    }
}

/// Seconds left, clamped to zero; `None` when the runtime is unknown.
pub fn remaining_secs(position: f64, duration: Option<f64>) -> Option<f64> {
    match duration {
        Some(duration) if duration > 0.0 && position.is_finite() => {
            Some((duration - position).max(0.0))
        }
        _ => None,
    }
}

/// A finished item never appears in continue watching. The tail rule only
/// applies to items longer than the tail itself, so a 10-second clip at 0:00
/// is not silently "finished".
pub fn is_finished(position: f64, duration: Option<f64>, completed: bool) -> bool {
    if completed {
        return true;
    }
    match duration {
        Some(duration) if duration > 0.0 && position.is_finite() => {
            let position = position.max(0.0);
            let fraction = position / duration * 100.0;
            fraction >= FINISHED_PERCENT
                || (duration > FINISHED_TAIL_SECS && duration - position <= FINISHED_TAIL_SECS)
        }
        _ => false,
    }
}

/// `M:SS` for short items, `H:MM:SS` for long ones.
pub fn format_duration(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return UNKNOWN_LABEL.to_owned();
    }
    let total = seconds.round() as u64;
    let hours = total / 3_600;
    let minutes = (total % 3_600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

/// One normalized item. Callers build these from a merged watch state plus
/// library metadata; `plays` comes from history the host already keeps.
#[derive(Debug, Clone, PartialEq)]
pub struct WatchEntry {
    /// Stable item key, e.g. a `path_key` or a library group key.
    pub key: String,
    pub title: String,
    pub kind: MediaKind,
    /// Artwork path or provider hint; the UI decides how to load it.
    pub artwork_hint: Option<String>,
    pub context: Option<SeriesContext>,
    pub position: f64,
    pub duration: Option<f64>,
    pub speed: f64,
    pub completed: bool,
    /// Unix seconds supplied by the host.
    pub last_played_at: i64,
    pub plays: u32,
}

impl WatchEntry {
    /// Build an entry from a merge result; the caller fills in display fields.
    pub fn from_merged(key: &str, title: String, kind: MediaKind, merged: &MergedWatch) -> Self {
        Self {
            key: key.to_owned(),
            title,
            kind,
            artwork_hint: None,
            context: None,
            position: merged.position,
            duration: merged.duration,
            speed: merged.speed,
            completed: merged.completed,
            last_played_at: merged.observed_at,
            plays: 0,
        }
    }
}

/// Display row for continue watching. Finished items never produce a row.
#[derive(Debug, Clone, PartialEq)]
pub struct ContinueRow {
    pub key: String,
    pub title: String,
    pub artwork_hint: Option<String>,
    pub kind: MediaKind,
    pub position: f64,
    pub duration: Option<f64>,
    pub percent: u8,
    pub remaining_secs: Option<f64>,
    pub last_played_at: i64,
    pub context: Option<SeriesContext>,
}

impl ContinueRow {
    pub fn from_entry(entry: &WatchEntry) -> Option<Self> {
        if is_finished(entry.position, entry.duration, entry.completed) {
            return None;
        }
        Some(Self {
            key: entry.key.clone(),
            title: entry.title.clone(),
            artwork_hint: entry.artwork_hint.clone(),
            kind: entry.kind,
            position: entry.position,
            duration: entry.duration,
            percent: percent(entry.position, entry.duration),
            remaining_secs: remaining_secs(entry.position, entry.duration),
            last_played_at: entry.last_played_at,
            context: entry.context.clone(),
        })
    }

    pub fn percent_label(&self) -> String {
        format!("{}%", self.percent)
    }

    pub fn remaining_label(&self) -> String {
        self.remaining_secs
            .map(format_duration)
            .unwrap_or_else(|| UNKNOWN_LABEL.to_owned())
    }

    pub fn context_label(&self) -> String {
        self.context
            .as_ref()
            .map(SeriesContext::label)
            .unwrap_or_default()
    }
}

/// Case-insensitive search plus kind / finished filtering.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContinueFilter {
    pub kind: Option<MediaKind>,
    pub search: Option<String>,
    pub hide_finished: bool,
}

impl ContinueFilter {
    pub fn matches(&self, entry: &WatchEntry) -> bool {
        if self.kind.is_some_and(|kind| kind != entry.kind) {
            return false;
        }
        if self.hide_finished && is_finished(entry.position, entry.duration, entry.completed) {
            return false;
        }
        let Some(needle) = self
            .search
            .as_deref()
            .map(str::trim)
            .filter(|query| !query.is_empty())
            .map(str::to_lowercase)
        else {
            return true;
        };
        let mut haystacks = vec![entry.title.to_lowercase(), entry.key.to_lowercase()];
        if let Some(context) = &entry.context {
            if let Some(show) = &context.show_title {
                haystacks.push(show.to_lowercase());
            }
            if let Some(title) = &context.episode_title {
                haystacks.push(title.to_lowercase());
            }
        }
        haystacks.iter().any(|text| text.contains(&needle))
    }
}

/// Bounds for ranked lists. `now` and any window are caller-supplied; `None`
/// window means all time. `cap` bounds the returned list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListOptions {
    pub cap: usize,
    pub window_secs: Option<i64>,
    pub now: i64,
}

impl Default for ListOptions {
    fn default() -> Self {
        Self {
            cap: DEFAULT_LIST_CAP,
            window_secs: None,
            now: 0,
        }
    }
}

fn within_window(last_played_at: i64, options: &ListOptions) -> bool {
    if last_played_at < 0 {
        return false;
    }
    match options.window_secs {
        None => true,
        Some(window) => {
            options.now >= last_played_at
                && options.now.saturating_sub(last_played_at) <= window.max(0)
        }
    }
}

/// Keep one entry per key: the most recently played, then the most played.
/// Sorting first makes the survivor independent of input order.
pub fn dedupe_entries(entries: Vec<WatchEntry>) -> Vec<WatchEntry> {
    let mut sorted = entries;
    sorted.sort_by(|a, b| {
        b.last_played_at
            .cmp(&a.last_played_at)
            .then_with(|| b.plays.cmp(&a.plays))
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.key.cmp(&b.key))
    });
    let mut best: BTreeMap<String, WatchEntry> = BTreeMap::new();
    for entry in sorted {
        best.entry(entry.key.clone()).or_insert(entry);
    }
    best.into_values().collect()
}

fn ranked(
    entries: Vec<WatchEntry>,
    options: &ListOptions,
    compare: impl Fn(&WatchEntry, &WatchEntry) -> Ordering,
) -> Vec<WatchEntry> {
    let mut entries: Vec<_> = dedupe_entries(entries)
        .into_iter()
        .filter(|entry| within_window(entry.last_played_at, options))
        .collect();
    entries.sort_by(compare);
    entries.truncate(options.cap);
    entries
}

/// Newest first, key ascending for ties.
pub fn recent(entries: Vec<WatchEntry>, options: &ListOptions) -> Vec<WatchEntry> {
    ranked(entries, options, |a, b| {
        b.last_played_at
            .cmp(&a.last_played_at)
            .then_with(|| a.key.cmp(&b.key))
    })
}

/// Most played first, then newest, then key ascending.
pub fn most_played(entries: Vec<WatchEntry>, options: &ListOptions) -> Vec<WatchEntry> {
    ranked(entries, options, |a, b| {
        b.plays
            .cmp(&a.plays)
            .then_with(|| b.last_played_at.cmp(&a.last_played_at))
            .then_with(|| a.key.cmp(&b.key))
    })
}

/// Continue-watching rows: filtered, windowed, newest first and capped.
pub fn continue_rows(
    entries: Vec<WatchEntry>,
    filter: &ContinueFilter,
    options: &ListOptions,
) -> Vec<ContinueRow> {
    let mut entries: Vec<_> = dedupe_entries(entries)
        .into_iter()
        .filter(|entry| filter.matches(entry) && within_window(entry.last_played_at, options))
        .collect();
    entries.sort_by(|a, b| {
        b.last_played_at
            .cmp(&a.last_played_at)
            .then_with(|| a.key.cmp(&b.key))
    });
    entries.truncate(options.cap);
    entries.iter().filter_map(ContinueRow::from_entry).collect()
}

/// Which source won a merge. Also the tie-breaker order: Db before Settings
/// before Snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WatchOrigin {
    Db,
    Settings,
    Snapshot,
}

/// One timestamped view of an item's progress. Settings maps and snapshots
/// carry no clock of their own, so the caller supplies `observed_at` (for
/// example the settings file mtime) when constructing those candidates.
#[derive(Debug, Clone, PartialEq)]
pub struct WatchCandidate {
    pub key: String,
    pub origin: WatchOrigin,
    pub position: f64,
    pub duration: Option<f64>,
    pub speed: f64,
    pub completed: bool,
    pub observed_at: i64,
}

impl WatchCandidate {
    pub fn from_db(key: impl Into<String>, state: &WatchState) -> Self {
        Self {
            key: key.into(),
            origin: WatchOrigin::Db,
            position: state.position_seconds,
            duration: state.duration_seconds,
            speed: state.playback_speed,
            completed: state.completed,
            observed_at: state.last_played_at,
        }
    }

    pub fn from_settings(
        key: impl Into<String>,
        position: f64,
        speed: f32,
        observed_at: i64,
    ) -> Self {
        Self {
            key: key.into(),
            origin: WatchOrigin::Settings,
            position,
            duration: None,
            speed: speed as f64,
            completed: false,
            observed_at,
        }
    }

    /// The caller must check that the snapshot's current item is `key`; only
    /// the progress and speed are taken from it.
    pub fn from_snapshot(
        key: impl Into<String>,
        snapshot: &QueueSnapshot,
        observed_at: i64,
    ) -> Self {
        Self {
            key: key.into(),
            origin: WatchOrigin::Snapshot,
            position: snapshot.position,
            duration: None,
            speed: snapshot.speed as f64,
            completed: false,
            observed_at,
        }
    }

    fn valid_for(&self, key: &str) -> bool {
        self.key == key
            && self.position.is_finite()
            && self.position >= 0.0
            && self.speed.is_finite()
            && self.speed > 0.0
            && self.observed_at >= 0
            && self
                .duration
                .is_none_or(|duration| duration.is_finite() && duration >= 0.0)
    }
}

/// The winning progress and how many candidates lost to it.
#[derive(Debug, Clone, PartialEq)]
pub struct MergedWatch {
    pub key: String,
    pub position: f64,
    pub duration: Option<f64>,
    pub speed: f64,
    pub completed: bool,
    pub observed_at: i64,
    pub source: WatchOrigin,
    pub superseded: usize,
}

/// Newest timestamp wins. Ties go to the higher-priority source, then the
/// deeper position, then the key for determinism. Invalid candidates are
/// dropped, not clamped.
pub fn merge_candidates(
    key: &str,
    candidates: impl IntoIterator<Item = WatchCandidate>,
) -> Option<MergedWatch> {
    let mut valid: Vec<_> = candidates
        .into_iter()
        .filter(|candidate| candidate.valid_for(key))
        .collect();
    if valid.is_empty() {
        return None;
    }
    valid.sort_by(|a, b| {
        b.observed_at
            .cmp(&a.observed_at)
            .then_with(|| a.origin.cmp(&b.origin))
            .then_with(|| b.position.total_cmp(&a.position))
            .then_with(|| a.key.cmp(&b.key))
    });
    let winner = valid.remove(0);
    let duration = winner
        .duration
        .or_else(|| valid.iter().find_map(|candidate| candidate.duration));
    Some(MergedWatch {
        key: winner.key,
        position: winner.position,
        duration,
        speed: winner.speed,
        completed: winner.completed,
        observed_at: winner.observed_at,
        source: winner.origin,
        superseded: valid.len(),
    })
}

/// Merge the three persisted shapes for one item directly.
pub fn merge_sources(
    key: &str,
    db: Option<&WatchState>,
    settings_positions: &BTreeMap<String, f64>,
    settings_speeds: &BTreeMap<String, f32>,
    settings_observed_at: i64,
    snapshot: Option<&QueueSnapshot>,
    snapshot_observed_at: i64,
) -> Option<MergedWatch> {
    let mut candidates = Vec::new();
    if let Some(state) = db {
        candidates.push(WatchCandidate::from_db(key, state));
    }
    if let Some(&position) = settings_positions.get(key) {
        let speed = settings_speeds.get(key).copied().unwrap_or(1.0);
        candidates.push(WatchCandidate::from_settings(
            key,
            position,
            speed,
            settings_observed_at,
        ));
    }
    if let Some(snapshot) = snapshot {
        candidates.push(WatchCandidate::from_snapshot(
            key,
            snapshot,
            snapshot_observed_at,
        ));
    }
    merge_candidates(key, candidates)
}

/// Explicit user operations. `at` is caller-supplied unix seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchAction {
    MarkWatched { at: i64 },
    MarkUnwatched { at: i64 },
    ResetProgress { at: i64 },
}

impl WatchAction {
    fn at(self) -> i64 {
        match self {
            Self::MarkWatched { at } | Self::MarkUnwatched { at } | Self::ResetProgress { at } => {
                at
            }
        }
    }
}

/// Database effect to execute. A delete removes the whole watch row; a save
/// uses `LibraryDb::save_watch_state(item_id, state)`.
#[derive(Debug, Clone, PartialEq)]
pub enum WatchWrite {
    Save(WatchState),
    Delete,
}

/// Output only: the caller performs the save/delete and the settings removals.
#[derive(Debug, Clone, PartialEq)]
pub struct WatchUpdatePlan {
    pub write: Option<WatchWrite>,
    /// Keys to drop from `Settings::resume_positions` and `resume_speeds`.
    pub clear_settings: Vec<String>,
}

impl WatchUpdatePlan {
    pub fn is_empty(&self) -> bool {
        self.write.is_none() && self.clear_settings.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchError {
    InvalidItemId,
    InvalidKey,
    InvalidPosition,
    InvalidDuration,
    InvalidSpeed,
    InvalidTimestamp,
}

impl fmt::Display for WatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidItemId => f.write_str("item id must be positive"),
            Self::InvalidKey => f.write_str("item key is empty"),
            Self::InvalidPosition => f.write_str("watch position must be finite and non-negative"),
            Self::InvalidDuration => f.write_str("watch duration must be finite and non-negative"),
            Self::InvalidSpeed => f.write_str("watch speed must be finite and positive"),
            Self::InvalidTimestamp => f.write_str("watch timestamp must be non-negative"),
        }
    }
}

impl std::error::Error for WatchError {}

fn validate_state(state: &WatchState) -> Result<(), WatchError> {
    if !state.position_seconds.is_finite() || state.position_seconds < 0.0 {
        return Err(WatchError::InvalidPosition);
    }
    if state
        .duration_seconds
        .is_some_and(|duration| !duration.is_finite() || duration < 0.0)
    {
        return Err(WatchError::InvalidDuration);
    }
    if !state.playback_speed.is_finite() || state.playback_speed <= 0.0 {
        return Err(WatchError::InvalidSpeed);
    }
    if state.last_played_at < 0 {
        return Err(WatchError::InvalidTimestamp);
    }
    Ok(())
}

/// Plan one mark / reset operation without changing anything.
///
/// Marking watched is monotonic: the saved position never drops below the
/// current one and the timestamp never moves backwards. Unwatching and
/// resetting are explicit full-state changes and may clear progress. An
/// already-watched item (or an already-clean one) yields no write, but the
/// settings resume entries are still cleared.
pub fn plan_action(
    item_id: i64,
    key: &str,
    current: Option<&WatchState>,
    action: WatchAction,
) -> Result<WatchUpdatePlan, WatchError> {
    if item_id <= 0 {
        return Err(WatchError::InvalidItemId);
    }
    if key.trim().is_empty() {
        return Err(WatchError::InvalidKey);
    }
    let at = action.at();
    if at < 0 {
        return Err(WatchError::InvalidTimestamp);
    }
    if let Some(state) = current {
        validate_state(state)?;
    }
    let last_played_at = current.map_or(at, |state| state.last_played_at.max(at));
    let write = match (action, current) {
        (WatchAction::MarkWatched { .. }, Some(state)) if state.completed => None,
        (WatchAction::MarkWatched { .. }, state) => {
            let duration = state.and_then(|state| state.duration_seconds);
            let position = state.map_or(0.0, |state| state.position_seconds);
            Some(WatchWrite::Save(WatchState {
                position_seconds: duration.map_or(position, |value| position.max(value)),
                duration_seconds: duration,
                playback_speed: state.map_or(1.0, |state| state.playback_speed),
                completed: true,
                last_played_at,
            }))
        }
        (WatchAction::MarkUnwatched { .. }, None) => None,
        (WatchAction::MarkUnwatched { .. }, Some(state))
            if !state.completed && state.position_seconds == 0.0 =>
        {
            None
        }
        (WatchAction::MarkUnwatched { .. }, Some(state)) => Some(WatchWrite::Save(WatchState {
            position_seconds: 0.0,
            duration_seconds: state.duration_seconds,
            playback_speed: state.playback_speed,
            completed: false,
            last_played_at,
        })),
        (WatchAction::ResetProgress { .. }, None) => None,
        (WatchAction::ResetProgress { .. }, Some(_)) => Some(WatchWrite::Delete),
    };
    Ok(WatchUpdatePlan {
        write,
        clear_settings: vec![key.to_owned()],
    })
}

/// Keyboard movement over a list of keys. Indices address the current list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavKey {
    Previous,
    Next,
    Home,
    End,
    PageUp,
    PageDown,
}

#[derive(Debug, Clone)]
pub struct WatchList {
    keys: Vec<String>,
    cursor: Option<usize>,
    anchor: Option<usize>,
    selected: BTreeSet<usize>,
    page_size: usize,
}

impl Default for WatchList {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl WatchList {
    pub fn new(keys: impl IntoIterator<Item = String>) -> Self {
        let keys: Vec<_> = keys.into_iter().collect();
        let cursor = (!keys.is_empty()).then_some(0);
        let selected = cursor.into_iter().collect();
        Self {
            keys,
            cursor,
            anchor: cursor,
            selected,
            page_size: DEFAULT_PAGE_SIZE,
        }
    }

    pub fn with_page_size(mut self, page_size: usize) -> Self {
        self.page_size = page_size.max(1);
        self
    }

    /// Replace the visible keys and reset cursor / selection.
    pub fn set_keys(&mut self, keys: impl IntoIterator<Item = String>) {
        *self = Self::new(keys);
    }

    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }

    pub fn anchor(&self) -> Option<usize> {
        self.anchor
    }

    pub fn current_key(&self) -> Option<&str> {
        self.cursor
            .and_then(|index| self.keys.get(index))
            .map(String::as_str)
    }

    pub fn selected_indices(&self) -> &BTreeSet<usize> {
        &self.selected
    }

    pub fn selected_keys(&self) -> Vec<&str> {
        self.selected
            .iter()
            .filter_map(|index| self.keys.get(*index).map(String::as_str))
            .collect()
    }

    pub fn navigate(&mut self, key: NavKey, extend: bool) {
        let len = self.keys.len();
        if len == 0 {
            return;
        }
        let current = self.cursor.unwrap_or(0);
        let target = match key {
            NavKey::Previous => current.saturating_sub(1),
            NavKey::Next => current.saturating_add(1).min(len - 1),
            NavKey::Home => 0,
            NavKey::End => len - 1,
            NavKey::PageUp => current.saturating_sub(self.page_size),
            NavKey::PageDown => current.saturating_add(self.page_size).min(len - 1),
        };
        self.move_to(target, extend);
    }

    fn move_to(&mut self, index: usize, extend: bool) {
        if index >= self.keys.len() {
            return;
        }
        let anchor = if extend {
            self.anchor.unwrap_or(self.cursor.unwrap_or(index))
        } else {
            index
        };
        self.cursor = Some(index);
        self.anchor = Some(anchor);
        self.selected = if extend {
            (anchor.min(index)..=anchor.max(index)).collect()
        } else {
            BTreeSet::from([index])
        };
    }

    pub fn toggle(&mut self, index: usize) {
        if index >= self.keys.len() {
            return;
        }
        self.cursor = Some(index);
        self.anchor = Some(index);
        if !self.selected.remove(&index) {
            self.selected.insert(index);
        }
    }

    pub fn select_all(&mut self) {
        self.anchor = Some(0);
        self.selected = (0..self.keys.len()).collect();
        self.cursor = self.selected.range(..).next_back().copied();
    }

    pub fn clear_selection(&mut self) {
        self.cursor = None;
        self.anchor = None;
        self.selected.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn entry(key: &str, position: f64, duration: Option<f64>, at: i64, plays: u32) -> WatchEntry {
        WatchEntry {
            key: key.to_owned(),
            title: key.to_owned(),
            kind: MediaKind::Movie,
            artwork_hint: None,
            context: None,
            position,
            duration,
            speed: 1.0,
            completed: false,
            last_played_at: at,
            plays,
        }
    }

    fn state(position: f64, duration: Option<f64>, at: i64) -> WatchState {
        WatchState {
            position_seconds: position,
            duration_seconds: duration,
            playback_speed: 1.25,
            completed: false,
            last_played_at: at,
        }
    }

    #[test]
    fn finished_threshold_uses_95_percent_or_last_30_seconds() {
        assert!(
            !is_finished(3_419.0, Some(3_600.0), false),
            "just below 95% of a long item"
        );
        assert!(is_finished(3_420.0, Some(3_600.0), false));
        assert!(
            is_finished(94.9, Some(100.0), false),
            "5.1s left hits the tail rule"
        );
        assert!(is_finished(70.0, Some(100.0), false));
        assert!(!is_finished(69.9, Some(100.0), false));
        assert!(is_finished(50.0, Some(60.0), true));
        assert!(
            !is_finished(0.0, Some(10.0), false),
            "short clips are not finished at 0"
        );
        assert!(
            is_finished(9.5, Some(10.0), false),
            "95% still applies to short clips"
        );
        assert!(!is_finished(10.0, None, false));
        assert!(!is_finished(f64::NAN, Some(100.0), false));
    }

    #[test]
    fn percent_and_remaining_formatting_are_bounded() {
        assert_eq!(percent(42.5, Some(100.0)), 43);
        assert_eq!(percent(-5.0, Some(100.0)), 0);
        assert_eq!(percent(500.0, Some(100.0)), 100);
        assert_eq!(percent(10.0, None), 0);
        assert_eq!(percent(10.0, Some(0.0)), 0);
        assert_eq!(remaining_secs(40.0, Some(100.0)), Some(60.0));
        assert_eq!(remaining_secs(120.0, Some(100.0)), Some(0.0));
        assert_eq!(remaining_secs(1.0, None), None);
        assert_eq!(format_duration(5.0), "0:05");
        assert_eq!(format_duration(65.4), "1:05");
        assert_eq!(format_duration(3_723.0), "1:02:03");
        assert_eq!(format_duration(f64::NAN), UNKNOWN_LABEL);

        let row = ContinueRow::from_entry(&entry("a", 42.0, Some(120.0), 1, 0)).unwrap();
        assert_eq!(row.percent_label(), "35%");
        assert_eq!(row.remaining_label(), "1:18");
    }

    #[test]
    fn series_context_labels_partial_and_full_episodes() {
        let full = SeriesContext {
            show_title: Some("Severance".into()),
            season: Some(2),
            episode: Some(3),
            episode_title: Some("Who Is Alive?".into()),
        };
        assert_eq!(full.label(), "Severance · S02E03 · Who Is Alive?");
        let partial = SeriesContext {
            episode: Some(7),
            ..Default::default()
        };
        assert_eq!(partial.label(), "E07");
        assert_eq!(SeriesContext::default().label(), "");

        let mut episode = entry("e", 10.0, Some(100.0), 1, 0);
        episode.context = Some(full);
        episode.kind = MediaKind::Episode;
        let row = ContinueRow::from_entry(&episode).unwrap();
        assert_eq!(row.context_label(), "Severance · S02E03 · Who Is Alive?");
    }

    #[test]
    fn merge_prefers_newest_then_source_then_position() {
        let older_db = WatchCandidate::from_db("a", &state(90.0, Some(100.0), 100));
        let settings = WatchCandidate::from_settings("a", 40.0, 1.5, 200);
        let snapshot = QueueSnapshot::new(vec![PathBuf::from("a")], 0, 60.0, 2.0);

        let winner = merge_candidates(
            "a",
            [
                older_db.clone(),
                settings,
                WatchCandidate::from_snapshot("a", &snapshot, 200),
            ],
        )
        .unwrap();
        assert_eq!(winner.source, WatchOrigin::Settings);
        assert_eq!(winner.position, 40.0);
        assert_eq!(winner.observed_at, 200);
        assert_eq!(winner.superseded, 2);

        let tied = merge_candidates(
            "a",
            [
                older_db.clone(),
                WatchCandidate::from_settings("a", 40.0, 1.5, 100),
            ],
        )
        .unwrap();
        assert_eq!(
            tied.source,
            WatchOrigin::Db,
            "Db wins an exact timestamp tie"
        );
        assert_eq!(tied.position, 90.0);
        assert_eq!(tied.duration, Some(100.0));

        let newer_db = WatchCandidate::from_db("a", &state(30.0, None, 300));
        let winner = merge_candidates("a", [older_db, newer_db]).unwrap();
        assert_eq!(winner.position, 30.0, "newest wins even with less progress");
        assert_eq!(
            winner.duration,
            Some(100.0),
            "runtime is metadata and is inherited from a superseded state"
        );
    }

    #[test]
    fn stale_and_invalid_candidates_are_ignored() {
        let positions = BTreeMap::from([("a".to_owned(), 40.0)]);
        let speeds = BTreeMap::new();
        let db = state(10.0, Some(100.0), 1_000);
        let merged = merge_sources("a", Some(&db), &positions, &speeds, 10, None, 0).unwrap();
        assert_eq!(merged.source, WatchOrigin::Db);
        assert_eq!(merged.superseded, 1);

        let no_db = merge_sources("a", None, &positions, &speeds, 10, None, -1).unwrap();
        assert_eq!(
            no_db.source,
            WatchOrigin::Settings,
            "negative clock is ignored"
        );

        let future = WatchCandidate::from_settings("a", 99.0, 1.0, -5);
        let nan = WatchCandidate::from_settings("a", f64::NAN, 1.0, 999);
        let wrong_key = WatchCandidate::from_db("b", &db);
        assert_eq!(
            merge_candidates("a", [future, nan, wrong_key]),
            None,
            "no valid candidate means no merge"
        );
    }

    #[test]
    fn mark_watched_is_monotonic_and_idempotent() {
        let current = state(40.0, Some(100.0), 500);
        let plan =
            plan_action(7, "a", Some(&current), WatchAction::MarkWatched { at: 400 }).unwrap();
        assert_eq!(plan.clear_settings, vec!["a"]);
        let Some(WatchWrite::Save(saved)) = plan.write else {
            panic!("expected a save");
        };
        assert!(saved.completed);
        assert_eq!(saved.position_seconds, 100.0);
        assert_eq!(saved.last_played_at, 500, "timestamp never regresses");
        assert_eq!(saved.playback_speed, 1.25);

        let completed = WatchState {
            completed: true,
            ..current
        };
        let plan = plan_action(
            7,
            "a",
            Some(&completed),
            WatchAction::MarkWatched { at: 900 },
        )
        .unwrap();
        assert!(plan.write.is_none(), "already watched is a no-op write");
        assert_eq!(plan.clear_settings, vec!["a"]);
    }

    #[test]
    fn unwatch_and_reset_plans_are_explicit() {
        let current = state(40.0, Some(100.0), 500);
        let unwatch = plan_action(
            7,
            "a",
            Some(&current),
            WatchAction::MarkUnwatched { at: 600 },
        )
        .unwrap();
        let Some(WatchWrite::Save(saved)) = unwatch.write else {
            panic!("expected a save");
        };
        assert!(!saved.completed);
        assert_eq!(saved.position_seconds, 0.0);
        assert_eq!(saved.duration_seconds, Some(100.0));
        assert_eq!(saved.last_played_at, 600);

        let reset = plan_action(
            7,
            "a",
            Some(&current),
            WatchAction::ResetProgress { at: 600 },
        )
        .unwrap();
        assert_eq!(reset.write, Some(WatchWrite::Delete));
        assert_eq!(reset.clear_settings, vec!["a"]);

        let clean = state(0.0, None, 500);
        let clean_reset =
            plan_action(7, "a", Some(&clean), WatchAction::ResetProgress { at: 600 }).unwrap();
        assert_eq!(clean_reset.write, Some(WatchWrite::Delete));

        let empty = plan_action(7, "a", None, WatchAction::MarkUnwatched { at: 600 }).unwrap();
        assert!(empty.write.is_none());
        assert_eq!(empty.clear_settings, vec!["a"]);
    }

    #[test]
    fn plan_validation_rejects_bad_inputs() {
        let current = state(10.0, Some(100.0), 5);
        assert_eq!(
            plan_action(0, "a", None, WatchAction::MarkWatched { at: 1 }),
            Err(WatchError::InvalidItemId)
        );
        assert_eq!(
            plan_action(1, "  ", None, WatchAction::MarkWatched { at: 1 }),
            Err(WatchError::InvalidKey)
        );
        assert_eq!(
            plan_action(1, "a", None, WatchAction::MarkWatched { at: -1 }),
            Err(WatchError::InvalidTimestamp)
        );
        for invalid in [
            WatchState {
                position_seconds: -1.0,
                ..current.clone()
            },
            WatchState {
                position_seconds: f64::NAN,
                ..current.clone()
            },
            WatchState {
                duration_seconds: Some(-1.0),
                ..current.clone()
            },
            WatchState {
                playback_speed: 0.0,
                ..current.clone()
            },
            WatchState {
                last_played_at: -1,
                ..current
            },
        ] {
            assert!(
                plan_action(1, "a", Some(&invalid), WatchAction::MarkWatched { at: 2 }).is_err()
            );
        }
    }

    #[test]
    fn dedupe_keeps_newest_and_ranking_is_stable() {
        let mut entries = vec![
            entry("b", 10.0, Some(100.0), 300, 9),
            entry("a", 20.0, Some(100.0), 100, 2),
            entry("a", 30.0, Some(100.0), 200, 1),
            entry("c", 40.0, Some(100.0), 400, 9),
        ];
        let options = ListOptions::default();
        let forward = recent(entries.clone(), &options);
        entries.reverse();
        let reversed = recent(entries.clone(), &options);
        assert_eq!(forward, reversed);
        assert_eq!(forward.len(), 3);
        assert_eq!(forward[0].key, "c");
        let a = forward.iter().find(|item| item.key == "a").unwrap();
        assert_eq!(a.position, 30.0, "newest duplicate wins");

        let played = most_played(entries, &options);
        assert_eq!(played[0].key, "c", "ties on plays fall back to newest");
        assert_eq!(played[1].key, "b");
    }

    #[test]
    fn caps_and_time_windows_bound_the_lists() {
        let options = ListOptions {
            cap: 2,
            window_secs: Some(100),
            now: 1_000,
        };
        let entries = vec![
            entry("old", 1.0, Some(100.0), 899, 5),
            entry("recent", 1.0, Some(100.0), 901, 1),
            entry("newest", 1.0, Some(100.0), 1_000, 1),
            entry("future", 1.0, Some(100.0), 1_001, 99),
            entry("negative", 1.0, Some(100.0), -1, 99),
        ];
        let list = recent(entries.clone(), &options);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].key, "newest");
        assert_eq!(list[1].key, "recent");

        let all_time = most_played(
            entries,
            &ListOptions {
                cap: 10,
                ..ListOptions::default()
            },
        );
        assert_eq!(
            all_time.len(),
            4,
            "no window keeps every key except the negative timestamp"
        );
    }

    #[test]
    fn filters_and_navigation_operate_on_the_visible_list() {
        let mut episodes = vec![
            entry("movie-a", 10.0, Some(100.0), 300, 1),
            entry("movie-b", 95.0, Some(100.0), 200, 1),
            entry("episode", 10.0, Some(100.0), 100, 1),
        ];
        episodes[2].kind = MediaKind::Episode;
        episodes[2].title = "Severance S02E03".into();
        episodes[2].context = Some(SeriesContext {
            show_title: Some("Severance".into()),
            season: Some(2),
            episode: Some(3),
            episode_title: None,
        });

        let rows = continue_rows(
            episodes.clone(),
            &ContinueFilter::default(),
            &ListOptions::default(),
        );
        assert_eq!(rows.len(), 2, "the 95% item is excluded");
        assert_eq!(rows[0].key, "movie-a");

        let movies = continue_rows(
            episodes.clone(),
            &ContinueFilter {
                kind: Some(MediaKind::Movie),
                ..Default::default()
            },
            &ListOptions::default(),
        );
        assert_eq!(movies.len(), 1);

        let searched = continue_rows(
            episodes,
            &ContinueFilter {
                search: Some("SEVERANCE".into()),
                ..Default::default()
            },
            &ListOptions::default(),
        );
        assert_eq!(searched.len(), 1);
        assert_eq!(searched[0].key, "episode");

        let keys = rows.iter().map(|row| row.key.clone());
        let mut list = WatchList::new(keys).with_page_size(1);
        assert_eq!(list.current_key(), Some("movie-a"));
        list.navigate(NavKey::Next, false);
        assert_eq!(list.current_key(), Some("episode"));
        list.navigate(NavKey::Home, true);
        assert_eq!(list.selected_keys(), vec!["movie-a", "episode"]);
        list.toggle(0);
        assert_eq!(list.selected_indices().len(), 1);
        list.clear_selection();
        assert_eq!(list.current_key(), None);
    }
}

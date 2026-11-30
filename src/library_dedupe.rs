//! Pure duplicate detection and merge planning for the local library.
//!
//! No GPUI, database writes, network or filesystem hashing: callers supply
//! [`DedupeItem`] snapshots (typically from `LibraryItem`, watch state and the
//! index row) and receive candidate pairs plus a plan that hides secondary
//! items instead of deleting them. Pair and override keys come from normalized
//! paths, so they survive a rescan that renumbers database ids.
//!
//! Comparisons are blocked by kind, year, title prefix/length and provider id;
//! each bucket and the overall result are capped so a large library cannot
//! trigger a quadratic scan. Ties are always broken by those stable keys, never
//! by input order.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::library::{LibraryItem, MediaKind};
use crate::library_search::normalize_tokens;
use crate::player::path_key;

/// At most this many items per blocking bucket are compared.
const MAX_BUCKET_ITEMS: usize = 32;
/// At most this many pair checks per blocking bucket.
const MAX_BUCKET_COMPARISONS: usize = 256;
/// Overall cap on returned pairs.
const MAX_PAIRS: usize = 2048;
/// Longer titles are not fuzzy-compared (edit distance is quadratic).
const MAX_TITLE_CHARS: usize = 128;
const UNKNOWN_YEAR: &str = "?";
const DEFAULT_RUNTIME_TOLERANCE: u64 = 120;
const DEFAULT_FUZZY_MIN: f64 = 0.8;

/// Watch facts supplied by the caller; nothing here reads storage.
#[derive(Debug, Clone, PartialEq)]
pub struct DedupeWatch {
    pub position_seconds: f64,
    pub duration_seconds: Option<f64>,
    pub playback_speed: f64,
    pub completed: bool,
    pub last_played_at: i64,
}

impl Default for DedupeWatch {
    fn default() -> Self {
        Self {
            position_seconds: 0.0,
            duration_seconds: None,
            playback_speed: 1.0,
            completed: false,
            last_played_at: 0,
        }
    }
}

impl From<&crate::library_db::WatchState> for DedupeWatch {
    fn from(state: &crate::library_db::WatchState) -> Self {
        Self {
            position_seconds: finite(state.position_seconds, 0.0).max(0.0),
            duration_seconds: state
                .duration_seconds
                .map(|value| finite(value, 0.0).max(0.0)),
            playback_speed: if finite(state.playback_speed, 1.0) > 0.0 {
                state.playback_speed
            } else {
                1.0
            },
            completed: state.completed,
            last_played_at: state.last_played_at.max(0),
        }
    }
}

impl DedupeWatch {
    /// Fraction watched, used to pick the primary copy.
    fn progress(&self) -> f64 {
        if self.completed {
            return 1.0;
        }
        match self.duration_seconds {
            Some(duration) if duration > 0.0 => (self.position_seconds / duration).clamp(0.0, 1.0),
            _ => 0.0,
        }
    }
}

fn finite(value: f64, fallback: f64) -> f64 {
    if value.is_finite() {
        value
    } else {
        fallback
    }
}

/// Where a copy came from. A lower `priority` is preferred as the primary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceInfo {
    pub id: String,
    pub name: Option<String>,
    pub priority: u32,
}

impl Default for SourceInfo {
    fn default() -> Self {
        Self {
            id: "local".into(),
            name: None,
            priority: 100,
        }
    }
}

/// One indexed copy as seen by the deduper.
#[derive(Debug, Clone, PartialEq)]
pub struct DedupeItem {
    pub path: PathBuf,
    pub kind: MediaKind,
    pub title: Option<String>,
    pub show_title: Option<String>,
    pub year: Option<u32>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub runtime_secs: Option<u64>,
    pub size_bytes: Option<u64>,
    pub provider_ids: Vec<(String, String)>,
    /// Whether a usable sidecar NFO was found for this copy.
    pub has_nfo: bool,
    pub artwork: Vec<PathBuf>,
    pub watch: DedupeWatch,
    pub created_at: u64,
    pub source: SourceInfo,
}

impl DedupeItem {
    /// Snapshot from a parsed library item. Callers add watch/source facts.
    pub fn from_library(item: &LibraryItem) -> Self {
        Self {
            path: item.path.clone(),
            kind: item.kind,
            title: item.metadata.title.clone(),
            show_title: item.metadata.show_title.clone(),
            year: item.metadata.year,
            season: item.metadata.season,
            episode: item.metadata.episode,
            runtime_secs: item.metadata.runtime_secs,
            size_bytes: None,
            provider_ids: item.metadata.provider_ids.clone(),
            // shortcut: LibraryItem does not record sidecar presence; this infers
            // it from NFO-only fields. Callers with a scanner should set `has_nfo`.
            has_nfo: item.metadata_issue.is_none()
                && (item.metadata.plot.is_some()
                    || !item.metadata.provider_ids.is_empty()
                    || !item.metadata.artwork.is_empty()),
            artwork: item.metadata.artwork.clone(),
            watch: DedupeWatch::default(),
            created_at: 0,
            source: SourceInfo::default(),
        }
    }

    /// Stable, case/slash-normalized identity. Does not use database ids.
    pub fn identity_key(&self) -> String {
        path_key(&self.path)
    }
}

/// Tunable comparison rules. `None` disables that extra evidence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DedupeOptions {
    pub runtime_tolerance_secs: Option<u64>,
    pub size_tolerance_bytes: Option<u64>,
    pub fuzzy_min_score: f64,
}

impl Default for DedupeOptions {
    fn default() -> Self {
        Self {
            runtime_tolerance_secs: Some(DEFAULT_RUNTIME_TOLERANCE),
            size_tolerance_bytes: None,
            fuzzy_min_score: DEFAULT_FUZZY_MIN,
        }
    }
}

/// Strongest evidence first: path > provider id > title/year/runtime >
/// title/year > fuzzy title.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Confidence {
    FuzzyTitle,
    TitleYear,
    TitleYearRuntime,
    SameProvider,
    SamePath,
}

impl Confidence {
    /// Stable 0-100 value for display or filtering.
    pub fn score(self) -> u8 {
        match self {
            Self::FuzzyTitle => 60,
            Self::TitleYear => 75,
            Self::TitleYearRuntime => 90,
            Self::SameProvider => 95,
            Self::SamePath => 100,
        }
    }
}

/// A suggested merge. `left`/`right` index the input slice; `key` is stable
/// across rescans and is the handle used for manual overrides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidatePair {
    pub left: usize,
    pub right: usize,
    pub key: String,
    pub confidence: Confidence,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DetectionStats {
    pub comparisons: usize,
    pub buckets: usize,
    /// True when a cap stopped the scan; more pairs may exist.
    pub truncated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DetectionResult {
    pub pairs: Vec<CandidatePair>,
    pub stats: DetectionStats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverrideAction {
    /// The user declined this suggestion.
    Dismissed,
    /// The user wants both copies kept and never suggested again.
    KeepBoth,
}

/// Manual decisions keyed by `CandidatePair::key`, so they survive rescans and
/// reordering. Both actions suppress the suggestion; the UI can label them
/// differently.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overrides {
    actions: BTreeMap<String, OverrideAction>,
}

impl Overrides {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&mut self, key: impl Into<String>, action: OverrideAction) {
        self.actions.insert(key.into(), action);
    }

    pub fn dismiss(&mut self, key: impl Into<String>) {
        self.set(key, OverrideAction::Dismissed);
    }

    pub fn keep_both(&mut self, key: impl Into<String>) {
        self.set(key, OverrideAction::KeepBoth);
    }

    pub fn clear(&mut self, key: &str) -> bool {
        self.actions.remove(key).is_some()
    }

    pub fn get(&self, key: &str) -> Option<OverrideAction> {
        self.actions.get(key).copied()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MergedWatch {
    pub position_seconds: f64,
    pub duration_seconds: Option<f64>,
    pub playback_speed: f64,
    pub completed: bool,
    pub last_played_at: i64,
}

impl MergedWatch {
    /// Ready for `LibraryDb::save_watch_state`; this module never calls it.
    pub fn to_db_state(&self) -> crate::library_db::WatchState {
        crate::library_db::WatchState {
            position_seconds: self.position_seconds,
            duration_seconds: self.duration_seconds,
            playback_speed: self.playback_speed,
            completed: self.completed,
            last_played_at: self.last_played_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MergePlan {
    /// Index of the copy to keep visible.
    pub primary: usize,
    /// Indices of the copies to hide (never delete).
    pub secondary: Vec<usize>,
    /// Stable keys of `secondary`, for the caller's hidden-item set.
    pub hidden: Vec<String>,
    pub watch: MergedWatch,
    /// Primary artwork first, then unique artwork from secondaries.
    pub artwork: Vec<PathBuf>,
    /// Copy whose NFO wins: the primary's when present, else the richest one.
    pub nfo_source: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeError {
    InvalidSelection,
    KindMismatch,
    YearMismatch,
}

impl std::fmt::Display for MergeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidSelection => "need at least two distinct, existing items",
            Self::KindMismatch => "cannot merge different media kinds",
            Self::YearMismatch => "cannot merge items with different years",
        })
    }
}

impl std::error::Error for MergeError {}

/// Find candidate pairs. Ordering is confidence-first, then stable pair key.
pub fn detect(
    items: &[DedupeItem],
    options: &DedupeOptions,
    overrides: &Overrides,
) -> DetectionResult {
    let mut stats = DetectionStats::default();
    let mut found: BTreeMap<String, CandidatePair> = BTreeMap::new();

    // Same-path copies are checked independently of metadata coverage.
    let mut paths: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, item) in items.iter().enumerate() {
        paths.entry(item.identity_key()).or_default().push(index);
    }
    stats.buckets += paths.len();
    for indices in paths.values() {
        if indices.len() < 2 {
            continue;
        }
        for (offset, &left) in indices.iter().enumerate().take(MAX_BUCKET_ITEMS) {
            for &right in indices
                .iter()
                .skip(offset + 1)
                .take(MAX_BUCKET_ITEMS - offset - 1)
            {
                stats.comparisons += 1;
                if items[left].kind != items[right].kind {
                    continue;
                }
                insert_pair(
                    &mut found,
                    items,
                    left,
                    right,
                    Confidence::SamePath,
                    overrides,
                );
                if found.len() >= MAX_PAIRS {
                    stats.truncated = true;
                    return finish(found, stats);
                }
            }
        }
    }

    // Blocking keys: provider ids plus several title views. Pairs found under
    // more than one key are deduplicated by their stable pair key.
    let mut buckets: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, item) in items.iter().enumerate() {
        for key in blocking_keys(item) {
            buckets.entry(key).or_default().push(index);
        }
    }
    stats.buckets += buckets.len();

    for indices in buckets.values() {
        let mut checked = 0usize;
        for (offset, &left) in indices.iter().enumerate().take(MAX_BUCKET_ITEMS) {
            for &right in indices
                .iter()
                .skip(offset + 1)
                .take(MAX_BUCKET_ITEMS - offset - 1)
            {
                if checked >= MAX_BUCKET_COMPARISONS {
                    stats.truncated = true;
                    break;
                }
                checked += 1;
                stats.comparisons += 1;
                let Some(confidence) = classify(&items[left], &items[right], options) else {
                    continue;
                };
                if confidence == Confidence::SamePath {
                    continue; // already recorded above
                }
                insert_pair(&mut found, items, left, right, confidence, overrides);
                if found.len() >= MAX_PAIRS {
                    stats.truncated = true;
                    return finish(found, stats);
                }
            }
            if checked >= MAX_BUCKET_COMPARISONS {
                break;
            }
        }
    }
    finish(found, stats)
}

fn finish(found: BTreeMap<String, CandidatePair>, stats: DetectionStats) -> DetectionResult {
    let mut pairs: Vec<CandidatePair> = found.into_values().collect();
    pairs.sort_by(|a, b| {
        b.confidence
            .cmp(&a.confidence)
            .then_with(|| a.key.cmp(&b.key))
    });
    DetectionResult { pairs, stats }
}

fn insert_pair(
    found: &mut BTreeMap<String, CandidatePair>,
    items: &[DedupeItem],
    left: usize,
    right: usize,
    confidence: Confidence,
    overrides: &Overrides,
) {
    let (left_index, right_index) = if items[left].identity_key() <= items[right].identity_key() {
        (left, right)
    } else {
        (right, left)
    };
    let key = pair_key(
        &items[left_index].identity_key(),
        &items[right_index].identity_key(),
    );
    if overrides.get(&key).is_some() {
        return;
    }
    let pair = CandidatePair {
        left: left_index,
        right: right_index,
        key: key.clone(),
        confidence,
    };
    found
        .entry(key)
        .and_modify(|existing| {
            if confidence > existing.confidence {
                *existing = pair.clone();
            }
        })
        .or_insert(pair);
}

fn pair_key(left: &str, right: &str) -> String {
    format!("{left}\u{0}{right}")
}

fn blocking_keys(item: &DedupeItem) -> Vec<String> {
    let year = year_key(item.year);
    let (title, compact) = match_title(item);
    let mut keys = vec![
        format!(
            "e:{kind}:{year}:{season}:{episode}:{title}",
            kind = kind_key(item.kind),
            season = item
                .season
                .map(|v| v.to_string())
                .unwrap_or_else(|| UNKNOWN_YEAR.into()),
            episode = item
                .episode
                .map(|v| v.to_string())
                .unwrap_or_else(|| UNKNOWN_YEAR.into()),
        ),
        format!("p:{}:{year}:{}", kind_key(item.kind), prefix(&compact)),
        // shortcut: title length bands miss long-range typos; the prefix and
        // provider buckets cover the common cases. Upgrade with trigram keys.
        format!(
            "b:{}:{year}:{}",
            kind_key(item.kind),
            compact.chars().count() / 3
        ),
    ];
    for (provider, id) in normalized_ids(item) {
        keys.push(format!(
            "i:{kind}:{provider}:{id}",
            kind = kind_key(item.kind)
        ));
    }
    keys
}

fn kind_key(kind: MediaKind) -> u8 {
    match kind {
        MediaKind::Movie => 0,
        MediaKind::Episode => 1,
        MediaKind::Other => 2,
    }
}

fn year_key(year: Option<u32>) -> String {
    year.map(|value| value.to_string())
        .unwrap_or_else(|| UNKNOWN_YEAR.into())
}

fn match_title(item: &DedupeItem) -> (String, String) {
    let title = item
        .title
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("");
    let show = item
        .show_title
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("");
    let combined = if item.kind == MediaKind::Episode && !show.is_empty() {
        format!("{show} {title}")
    } else {
        title.to_owned()
    };
    let tokens = normalize_tokens(&combined);
    let compact = tokens.concat();
    (tokens.join(" "), compact)
}

fn prefix(compact: &str) -> String {
    compact.chars().take(3).collect()
}

fn normalized_ids(item: &DedupeItem) -> Vec<(String, String)> {
    item.provider_ids
        .iter()
        .map(|(provider, id)| (provider.trim().to_ascii_lowercase(), id.trim().to_owned()))
        .filter(|(provider, id)| {
            !provider.is_empty()
                && !id.is_empty()
                && provider.len() <= 32
                && id.len() <= 64
                && !provider.chars().any(char::is_control)
                && !id.chars().any(char::is_control)
        })
        .collect()
}

fn optional_equal(a: Option<u32>, b: Option<u32>) -> bool {
    match (a, b) {
        (Some(left), Some(right)) => left == right,
        _ => true,
    }
}

fn years_compatible(a: Option<u32>, b: Option<u32>) -> bool {
    optional_equal(a, b)
}

fn episodes_compatible(a: &DedupeItem, b: &DedupeItem) -> bool {
    a.kind != MediaKind::Episode
        || (optional_equal(a.season, b.season) && optional_equal(a.episode, b.episode))
}

fn classify(a: &DedupeItem, b: &DedupeItem, options: &DedupeOptions) -> Option<Confidence> {
    if a.kind != b.kind || a.kind == MediaKind::Other {
        return None;
    }
    if !years_compatible(a.year, b.year) || !episodes_compatible(a, b) {
        return None;
    }
    if a.identity_key() == b.identity_key() {
        return Some(Confidence::SamePath);
    }
    let a_ids = normalized_ids(a);
    let b_ids = normalized_ids(b);
    if a_ids.iter().any(|id| b_ids.contains(id)) {
        return Some(Confidence::SameProvider);
    }
    let (a_title, a_compact) = match_title(a);
    let (b_title, b_compact) = match_title(b);
    if a.year.is_some() && b.year.is_some() && a_title == b_title {
        return Some(if supporting_evidence(a, b, options) {
            Confidence::TitleYearRuntime
        } else {
            Confidence::TitleYear
        });
    }
    let threshold = if options.fuzzy_min_score.is_finite() {
        options.fuzzy_min_score.clamp(0.0, 1.0)
    } else {
        DEFAULT_FUZZY_MIN
    };
    (similarity(&a_compact, &b_compact) >= threshold).then_some(Confidence::FuzzyTitle)
}

fn supporting_evidence(a: &DedupeItem, b: &DedupeItem, options: &DedupeOptions) -> bool {
    if let Some(tolerance) = options.runtime_tolerance_secs {
        if let (Some(left), Some(right)) = (a.runtime_secs, b.runtime_secs) {
            if left.abs_diff(right) <= tolerance {
                return true;
            }
        }
    }
    if let Some(tolerance) = options.size_tolerance_bytes {
        if let (Some(left), Some(right)) = (a.size_bytes, b.size_bytes) {
            if left.abs_diff(right) <= tolerance {
                return true;
            }
        }
    }
    false
}

/// Levenshtein similarity over compact titles.
fn similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    if a.is_empty()
        || b.is_empty()
        || a.chars().count() > MAX_TITLE_CHARS
        || b.chars().count() > MAX_TITLE_CHARS
    {
        return 0.0;
    }
    let left: Vec<char> = a.chars().collect();
    let right: Vec<char> = b.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0usize; right.len() + 1];
    for (row, ch) in left.iter().enumerate() {
        current[0] = row + 1;
        for (column, other) in right.iter().enumerate() {
            let cost = usize::from(ch != other);
            current[column + 1] = (previous[column + 1] + 1)
                .min(current[column] + 1)
                .min(previous[column] + cost);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    1.0 - previous[right.len()] as f64 / left.len().max(right.len()) as f64
}

/// Build a plan for one suggested group. Validation blocks cross-kind and
/// cross-year merges even if a caller hand-picks indices.
pub fn plan_merge(items: &[DedupeItem], selection: &[usize]) -> Result<MergePlan, MergeError> {
    if selection.len() < 2 || selection.iter().any(|index| *index >= items.len()) || {
        let mut unique = BTreeSet::new();
        !selection.iter().all(|index| unique.insert(*index))
    } {
        return Err(MergeError::InvalidSelection);
    }
    let kind = items[selection[0]].kind;
    if selection.iter().any(|index| items[*index].kind != kind) {
        return Err(MergeError::KindMismatch);
    }
    if selection
        .iter()
        .any(|index| !years_compatible(items[selection[0]].year, items[*index].year))
    {
        return Err(MergeError::YearMismatch);
    }

    let mut ordered: Vec<usize> = selection.to_vec();
    ordered.sort_by(|&a, &b| compare_primary(&items[a], &items[b]).then_with(|| a.cmp(&b)));
    let primary = ordered[0];
    let mut secondary: Vec<usize> = ordered[1..].to_vec();
    secondary.sort();
    let hidden: Vec<String> = secondary
        .iter()
        .map(|index| items[*index].identity_key())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let watch = merged_watch(&ordered, items);
    let mut artwork = Vec::new();
    let mut seen = BTreeSet::new();
    for index in &ordered {
        for path in &items[*index].artwork {
            if seen.insert(path_key(path)) {
                artwork.push(path.clone());
            }
        }
    }

    let nfo_source = if items[primary].has_nfo {
        Some(primary)
    } else {
        ordered
            .iter()
            .copied()
            .filter(|index| items[*index].has_nfo)
            .max_by(|&a, &b| {
                nfo_richness(&items[a])
                    .cmp(&nfo_richness(&items[b]))
                    .then_with(|| compare_primary(&items[a], &items[b]))
            })
    };

    Ok(MergePlan {
        primary,
        secondary,
        hidden,
        watch,
        artwork,
        nfo_source,
    })
}

fn compare_primary(a: &DedupeItem, b: &DedupeItem) -> Ordering {
    b.watch
        .progress()
        .total_cmp(&a.watch.progress())
        .then_with(|| b.watch.completed.cmp(&a.watch.completed))
        .then_with(|| b.watch.last_played_at.cmp(&a.watch.last_played_at))
        .then_with(|| b.created_at.cmp(&a.created_at))
        .then_with(|| a.source.priority.cmp(&b.source.priority))
        .then_with(|| a.source.id.cmp(&b.source.id))
        .then_with(|| a.identity_key().cmp(&b.identity_key()))
}

fn nfo_richness(item: &DedupeItem) -> usize {
    [
        item.title.is_some(),
        item.show_title.is_some(),
        item.year.is_some(),
        item.runtime_secs.is_some(),
        item.season.is_some(),
        item.episode.is_some(),
    ]
    .iter()
    .filter(|present| **present)
    .count()
}

fn merged_watch(ordered: &[usize], items: &[DedupeItem]) -> MergedWatch {
    let primary = &items[ordered[0]];
    MergedWatch {
        position_seconds: ordered
            .iter()
            .map(|index| finite(items[*index].watch.position_seconds, 0.0).max(0.0))
            .fold(0.0_f64, f64::max),
        duration_seconds: ordered
            .iter()
            .filter_map(|index| items[*index].watch.duration_seconds)
            .filter(|value| value.is_finite() && *value >= 0.0)
            .fold(
                primary
                    .watch
                    .duration_seconds
                    .filter(|value| value.is_finite() && *value >= 0.0),
                |best, value| Some(best.map_or(value, |current: f64| current.max(value))),
            ),
        playback_speed: if finite(primary.watch.playback_speed, 1.0) > 0.0 {
            primary.watch.playback_speed
        } else {
            1.0
        },
        completed: ordered.iter().any(|index| items[*index].watch.completed),
        last_played_at: ordered
            .iter()
            .map(|index| items[*index].watch.last_played_at.max(0))
            .max()
            .unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn item(path: &str, title: &str, year: Option<u32>) -> DedupeItem {
        DedupeItem {
            path: PathBuf::from(path),
            kind: MediaKind::Movie,
            title: Some(title.into()),
            show_title: None,
            year,
            season: None,
            episode: None,
            runtime_secs: Some(6000),
            size_bytes: None,
            provider_ids: Vec::new(),
            has_nfo: false,
            artwork: Vec::new(),
            watch: DedupeWatch::default(),
            created_at: 100,
            source: SourceInfo::default(),
        }
    }

    fn detect_all(items: &[DedupeItem]) -> DetectionResult {
        detect(items, &DedupeOptions::default(), &Overrides::new())
    }

    #[test]
    fn same_path_duplicates_are_always_candidates() {
        let a = item("C:/lib/Movie.mkv", "Movie", Some(1999));
        let mut b = item("c:\\lib\\movie.MKV", "", None);
        b.runtime_secs = None; // metadata differs; the path still wins

        let result = detect_all(&[a.clone(), b.clone()]);
        assert_eq!(result.pairs.len(), 1);
        assert_eq!(result.pairs[0].confidence, Confidence::SamePath);

        // Cross-kind copies of one path are a metadata conflict, not a merge.
        b.kind = MediaKind::Episode;
        assert!(detect_all(&[a.clone(), b]).pairs.is_empty());

        // Missing titles and years do not hide an exact path duplicate.
        let missing = DedupeItem {
            title: None,
            year: None,
            ..a.clone()
        };
        let result = detect_all(&[a, missing]);
        assert_eq!(result.pairs[0].confidence, Confidence::SamePath);
    }

    #[test]
    fn provider_ids_outrank_titles_and_are_kind_scoped() {
        let mut a = item("a.mkv", "Alpha", Some(2001));
        a.provider_ids = vec![("tmdb".into(), "42".into())];
        let mut b = item("b.mkv", "Completely Different", Some(2001));
        b.provider_ids = vec![("TMDB".into(), " 42 ".into())];
        let c = item("c.mkv", "Alpha", Some(2001));
        let mut episode = item("d.mkv", "Alpha", Some(2001));
        episode.kind = MediaKind::Episode;
        episode.provider_ids = vec![("tmdb".into(), "42".into())];

        let result = detect_all(&[a, b, c, episode]);
        assert_eq!(result.pairs.len(), 2);
        assert_eq!(result.pairs[0].confidence, Confidence::SameProvider);
        assert_eq!(result.pairs[1].confidence, Confidence::TitleYearRuntime);
    }

    #[test]
    fn title_year_runtime_beats_title_year_and_blocks_other_years() {
        let mut a = item("a.mkv", "Arrival", Some(2016));
        a.runtime_secs = Some(6960);
        let mut b = item("b.mkv", "Arrival", Some(2016));
        b.runtime_secs = Some(7020);
        let mut c = item("c.mkv", "Arrival", Some(2016));
        c.runtime_secs = Some(5400);
        let other_year = item("d.mkv", "Arrival", Some(1999));

        let result = detect_all(&[a.clone(), b, c, other_year]);
        assert_eq!(result.pairs.len(), 3);
        assert_eq!(result.pairs[0].confidence, Confidence::TitleYearRuntime);
        assert_eq!(
            result.pairs[1..]
                .iter()
                .map(|pair| pair.confidence)
                .collect::<Vec<_>>(),
            vec![Confidence::TitleYear, Confidence::TitleYear]
        );

        // Size is optional evidence: none means title+year only.
        let a_sized = DedupeItem {
            size_bytes: Some(1000),
            ..a.clone()
        };
        let b_sized = DedupeItem {
            path: PathBuf::from("b-sized.mkv"),
            size_bytes: Some(1001),
            ..a.clone()
        };
        let no_size = DedupeOptions {
            runtime_tolerance_secs: None,
            ..DedupeOptions::default()
        };
        let result = detect(
            &[a_sized.clone(), b_sized.clone()],
            &no_size,
            &Overrides::new(),
        );
        assert_eq!(result.pairs[0].confidence, Confidence::TitleYear);

        let with_size = DedupeOptions {
            runtime_tolerance_secs: None,
            size_tolerance_bytes: Some(8),
            ..DedupeOptions::default()
        };
        let result = detect(&[a_sized, b_sized], &with_size, &Overrides::new());
        assert_eq!(result.pairs[0].confidence, Confidence::TitleYearRuntime);
    }

    #[test]
    fn fuzzy_titles_match_only_with_compatible_metadata() {
        let a = item("a.mkv", "The Matrix", Some(1999));
        let mut typo = item("b.mkv", "The Matrx", Some(1999));
        let other = item("c.mkv", "The Godfather", Some(1999));
        let mut wrong_year = item("d.mkv", "The Matrx", Some(2003));

        let result = detect_all(&[a.clone(), typo.clone(), other, wrong_year.clone()]);
        assert_eq!(result.pairs.len(), 1);
        assert_eq!(result.pairs[0].confidence, Confidence::FuzzyTitle);

        typo.year = None;
        let result = detect_all(&[a, typo]);
        assert_eq!(result.pairs.len(), 0); // unknown years block across buckets

        wrong_year.year = None;
        let result = detect_all(&[wrong_year.clone(), wrong_year]);
        assert_eq!(result.pairs[0].confidence, Confidence::SamePath);
    }

    #[test]
    fn no_cross_kind_episode_or_year_merges() {
        let movie = item("a.mkv", "Pilot", Some(2001));
        let episode = DedupeItem {
            kind: MediaKind::Episode,
            show_title: Some("Pilot".into()),
            ..item("b.mkv", "Pilot", Some(2001))
        };
        let first = DedupeItem {
            kind: MediaKind::Episode,
            show_title: Some("Show".into()),
            season: Some(1),
            episode: Some(1),
            ..item("c.mkv", "Pilot", Some(2001))
        };
        let second = DedupeItem {
            kind: MediaKind::Episode,
            show_title: Some("Show".into()),
            season: Some(1),
            episode: Some(2),
            ..item("d.mkv", "Pilot", Some(2001))
        };

        let result = detect_all(&[
            movie.clone(),
            episode.clone(),
            first.clone(),
            second.clone(),
        ]);
        assert!(result.pairs.is_empty());
        assert_eq!(
            plan_merge(&[movie.clone(), episode], &[0, 1]),
            Err(MergeError::KindMismatch)
        );
        assert_eq!(
            plan_merge(&[movie.clone(), first], &[0, 1]),
            Err(MergeError::KindMismatch)
        );

        let other_year = item("e.mkv", "Pilot", Some(2002));
        assert_eq!(
            plan_merge(&[movie, other_year], &[0, 1]),
            Err(MergeError::YearMismatch)
        );
    }

    #[test]
    fn buckets_bound_comparisons_and_pair_count() {
        let items: Vec<DedupeItem> = (0..120)
            .map(|index| item(&format!("C:/lib/movie-{index:03}.mkv"), "Same", Some(2010)))
            .collect();
        let result = detect_all(&items);
        assert!(result.stats.truncated);
        assert!(result.stats.comparisons <= MAX_BUCKET_COMPARISONS * result.stats.buckets);
        assert!(result.pairs.len() <= MAX_BUCKET_COMPARISONS);
        assert!(result
            .pairs
            .windows(2)
            .all(|pair| pair[0].confidence >= pair[1].confidence));
    }

    #[test]
    fn merge_plan_prefers_progress_then_newest_then_source() {
        let mut low = item("low.mkv", "Movie", Some(2000));
        low.watch.position_seconds = 300.0;
        low.watch.duration_seconds = Some(6000.0);
        low.source.priority = 10;

        let mut high = item("high.mkv", "Movie", Some(2000));
        high.watch.position_seconds = 3000.0;
        high.watch.duration_seconds = Some(6000.0);
        high.watch.last_played_at = 5;
        high.source.priority = 90;

        let mut newer = item("newer.mkv", "Movie", Some(2000));
        newer.watch.position_seconds = 3000.0;
        newer.watch.duration_seconds = Some(6000.0);
        newer.watch.last_played_at = 50;
        newer.source.priority = 80;

        let plan = plan_merge(&[low, high.clone(), newer.clone()], &[0, 1, 2]).unwrap();
        assert_eq!(plan.primary, 2); // progress ties, newest wins over source

        let mut tied = high;
        tied.watch.last_played_at = 50;
        let plan = plan_merge(&[tied.clone(), newer.clone()], &[0, 1]).unwrap();
        assert_eq!(plan.primary, 1); // equal facts: preferred source wins
        assert_eq!(plan.hidden, vec![tied.identity_key()]);
    }

    #[test]
    fn merge_plan_preserves_watch_artwork_and_nfo() {
        let mut primary = item("primary.mkv", "Movie", Some(2000));
        primary.watch.position_seconds = 100.0;
        primary.watch.duration_seconds = Some(6000.0);
        primary.watch.playback_speed = 1.25;
        primary.watch.last_played_at = 20;
        primary.has_nfo = true;
        primary.artwork = vec![PathBuf::from("primary.jpg")];

        let mut secondary = item("secondary.mkv", "Movie", Some(2000));
        secondary.watch.position_seconds = 500.0;
        secondary.watch.duration_seconds = Some(7000.0);
        secondary.watch.completed = true;
        secondary.watch.last_played_at = 30;
        secondary.watch.playback_speed = 0.75;
        secondary.has_nfo = true;
        secondary.artwork = vec![PathBuf::from("secondary.jpg"), PathBuf::from("primary.jpg")];

        let plan = plan_merge(&[primary.clone(), secondary.clone()], &[0, 1]).unwrap();
        assert_eq!(plan.primary, 1); // most progress wins
        assert_eq!(plan.watch.position_seconds, 500.0);
        assert_eq!(plan.watch.duration_seconds, Some(7000.0));
        assert!(plan.watch.completed);
        assert_eq!(plan.watch.last_played_at, 30);
        assert_eq!(plan.watch.playback_speed, 0.75);
        assert_eq!(plan.watch.to_db_state().position_seconds, 500.0);
        assert_eq!(plan.artwork.len(), 2);
        assert_eq!(plan.artwork[0], PathBuf::from("secondary.jpg"));
        assert_eq!(plan.nfo_source, Some(1));

        // Without an NFO on the primary, the richest sidecar wins.
        primary.has_nfo = false;
        secondary.has_nfo = false;
        let mut third = item("third.mkv", "Movie", Some(2000));
        third.has_nfo = true;
        third.runtime_secs = Some(6000);
        let plan = plan_merge(&[primary.clone(), secondary.clone(), third], &[0, 1, 2]).unwrap();
        assert_eq!(plan.nfo_source, Some(2));

        secondary.has_nfo = false;
        let plan = plan_merge(&[primary, secondary], &[0, 1]).unwrap();
        assert_eq!(plan.nfo_source, None);
    }

    #[test]
    fn overrides_are_stable_across_rescans_and_input_order() {
        let a = item("C:/lib/a.mkv", "Movie", Some(2000));
        let b = item("C:/lib/b.mkv", "Movie", Some(2000));
        let first = detect_all(&[a.clone(), b.clone()]);
        assert_eq!(first.pairs.len(), 1);
        let key = first.pairs[0].key.clone();

        let reversed = detect_all(&[b.clone(), a.clone()]);
        assert_eq!(reversed.pairs[0].key, key);
        assert_eq!(reversed.pairs[0].left, 1); // left/right follow stable keys
        assert_eq!(reversed.pairs[0].right, 0);

        let mut overrides = Overrides::new();
        overrides.keep_both(&key);
        assert_eq!(overrides.get(&key), Some(OverrideAction::KeepBoth));
        assert!(detect(
            &[b.clone(), a.clone()],
            &DedupeOptions::default(),
            &overrides
        )
        .pairs
        .is_empty());

        overrides.set(&key, OverrideAction::Dismissed);
        assert!(detect(
            &[a.clone(), b.clone()],
            &DedupeOptions::default(),
            &overrides
        )
        .pairs
        .is_empty());
        assert!(overrides.clear(&key));
        assert_eq!(detect_all(&[a, b]).pairs[0].key, key);
    }

    #[test]
    fn from_library_maps_watch_state_and_local_metadata() {
        let local = crate::library::LibraryItem {
            path: PathBuf::from("C:/lib/Movie.mkv"),
            kind: MediaKind::Movie,
            metadata: crate::library::LocalMetadata {
                title: Some("Movie".into()),
                year: Some(2000),
                runtime_secs: Some(6000),
                artwork: vec![PathBuf::from("poster.jpg")],
                plot: Some("Plot".into()),
                ..Default::default()
            },
            metadata_issue: None,
            sidecars: Default::default(),
        };
        let snapshot = DedupeItem::from_library(&local);
        assert_eq!(snapshot.title.as_deref(), Some("Movie"));
        assert_eq!(snapshot.runtime_secs, Some(6000));
        assert!(snapshot.has_nfo);
        assert_eq!(snapshot.artwork.len(), 1);

        let state = crate::library_db::WatchState {
            position_seconds: 42.0,
            duration_seconds: Some(6000.0),
            playback_speed: 1.5,
            completed: false,
            last_played_at: 99,
        };
        let watch = DedupeWatch::from(&state);
        assert_eq!(watch.position_seconds, 42.0);
        assert_eq!(watch.last_played_at, 99);
    }
}

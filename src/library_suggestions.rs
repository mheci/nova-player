//! UI-free ranking of candidate library folders.
//!
//! Pure and storage-free: the host supplies candidate roots and their cheap
//! counters (media file count, bytes, depth, last modified), plus the paths
//! already used as sources. Nothing here walks the filesystem, reads a clock,
//! opens a database or touches GPUI. All scoring is relative to the supplied
//! candidates, so the same input always yields the same ranked suggestions.
//!
//! System/app/temp/cache folders, missing or read-only paths, and folders
//! covered by an existing source are rejected. Overlapping candidates are
//! collapsed to the denser side of the pair; ties prefer the parent.

use std::path::{Path, PathBuf};

use crate::player::path_key;

/// Default number of suggestions a host should show.
pub const DEFAULT_MAX_SUGGESTIONS: usize = 5;
/// Hard cap on returned suggestions, whatever the caller asks for.
pub const MAX_SUGGESTIONS: usize = 10;
/// Shortest explanation kept per suggestion.
const MAX_REASONS: usize = 4;
/// Files at which the confidence evidence for density saturates.
const CONFIDENCE_FILE_SCALE: f64 = 100.0;
/// Cap on the combined name-hint bonus.
const MAX_HINT_BONUS: f64 = 0.2;
/// Weights sum to 1.0, keeping `score` within `0.0..=1.0`.
const DENSITY_WEIGHT: f64 = 0.5;
const RECENCY_WEIGHT: f64 = 0.2;
const BYTES_WEIGHT: f64 = 0.1;

/// `(display label, path-token aliases, individual bonus)`. Aliases are
/// matched as whole path components, so `TV Shows` matches `TV` but `Tvasco`
/// does not.
const NAME_HINTS: &[(&str, &[&str], f64)] = &[
    ("Movies", &["movies", "movie", "films", "film"], 0.12),
    ("TV", &["tv", "series", "shows", "show"], 0.12),
    ("Music", &["music", "audio", "songs", "song"], 0.12),
    ("Anime", &["anime"], 0.15),
    ("Downloads", &["downloads", "download"], 0.04),
];

/// Components that are never useful library roots. Matching a component also
/// rejects anything below it (e.g. `AppData\Local\Temp\Movies`).
const EXCLUDED_DIR_NAMES: &[&str] = &[
    "windows",
    "windows.old",
    "system32",
    "syswow64",
    "system volume information",
    "$recycle.bin",
    "recycler",
    "recovery",
    "perflogs",
    "program files",
    "program files (x86)",
    "programdata",
    "appdata",
    "application data",
    "local settings",
    "documents and settings",
    "msocache",
    "installer",
    "assembly",
    "temp",
    "tmp",
    "cache",
    "caches",
    "node_modules",
    "etc",
    "var",
    "proc",
    "sys",
    "dev",
    "lost+found",
];

/// One candidate root with the counters the host already has. No field is
/// probed here; `exists` and `writable` let the host report access facts
/// without violating the storage-free boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderCandidate {
    pub path: PathBuf,
    pub media_files: u64,
    pub media_bytes: u64,
    /// Levels of the media tree the counters cover, used for density.
    pub depth: u32,
    /// Unix seconds of the newest media file, when known.
    pub last_modified: Option<i64>,
    pub exists: bool,
    pub writable: bool,
}

impl FolderCandidate {
    /// Build an accessible candidate; flip `exists`/`writable` if the host
    /// found the path missing or read-only.
    pub fn new(
        path: impl Into<PathBuf>,
        media_files: u64,
        media_bytes: u64,
        depth: u32,
        last_modified: Option<i64>,
    ) -> Self {
        Self {
            path: path.into(),
            media_files,
            media_bytes,
            depth,
            last_modified,
            exists: true,
            writable: true,
        }
    }

    /// Media files per level of tree. A flat folder with 10 files and a
    /// five-level folder with 50 files both score 10.
    fn density(&self) -> f64 {
        self.media_files as f64 / self.depth.max(1) as f64
    }
}

/// One scored, display-ready suggestion.
#[derive(Debug, Clone, PartialEq)]
pub struct FolderSuggestion {
    pub path: PathBuf,
    /// Relative quality in `0.0..=1.0`; higher is better.
    pub score: f64,
    /// Strength of the underlying evidence as a percentage (`0..=100`).
    pub confidence: u8,
    /// Short, host-displayable explanation fragments.
    pub reasons: Vec<String>,
}

/// Rank candidate folders, excluding anything already covered by
/// `existing_sources`. At most `max_suggestions` (clamped to
/// [`MAX_SUGGESTIONS`]) suggestions are returned, best first.
pub fn suggest_folders(
    candidates: &[FolderCandidate],
    existing_sources: &[PathBuf],
    max_suggestions: usize,
) -> Vec<FolderSuggestion> {
    let limit = max_suggestions.min(MAX_SUGGESTIONS);
    if limit == 0 {
        return Vec::new();
    }

    let existing: Vec<String> = existing_sources.iter().map(|path| path_key(path)).collect();
    let mut eligible: Vec<&FolderCandidate> = candidates
        .iter()
        .filter(|candidate| is_eligible(candidate, &existing))
        .collect();
    eligible.sort_by(|a, b| {
        path_key(&a.path)
            .cmp(&path_key(&b.path))
            .then_with(|| a.path.cmp(&b.path))
    });

    let suppressed = dedupe_nested(&eligible);
    let eligible: Vec<_> = eligible
        .into_iter()
        .zip(suppressed)
        .filter_map(|(candidate, drop)| (!drop).then_some(candidate))
        .collect();

    let max_density = eligible
        .iter()
        .map(|candidate| candidate.density())
        .fold(0.0_f64, f64::max);
    let max_bytes = eligible
        .iter()
        .map(|candidate| candidate.media_bytes)
        .max()
        .unwrap_or_default();
    let modified: Vec<i64> = eligible
        .iter()
        .filter_map(|candidate| candidate.last_modified)
        .collect();
    let oldest = modified.iter().copied().min();
    let newest = modified.iter().copied().max();

    let mut suggestions: Vec<FolderSuggestion> = eligible
        .into_iter()
        .map(|candidate| score_candidate(candidate, max_density, max_bytes, oldest, newest))
        .collect();
    suggestions.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.confidence.cmp(&a.confidence))
            .then_with(|| path_key(&a.path).cmp(&path_key(&b.path)))
            .then_with(|| a.path.cmp(&b.path))
    });
    suggestions.truncate(limit);
    suggestions
}

/// Reject candidates the host cannot use or that an existing source covers.
fn is_eligible(candidate: &FolderCandidate, existing: &[String]) -> bool {
    if candidate.media_files == 0 || !candidate.exists || !candidate.writable {
        return false;
    }
    if !candidate.path.is_absolute() {
        return false;
    }
    let mut saw_component = false;
    for component in candidate.path.components() {
        saw_component = true;
        let name = component.as_os_str().to_string_lossy();
        if name.starts_with('.')
            || EXCLUDED_DIR_NAMES
                .iter()
                .any(|excluded| name.eq_ignore_ascii_case(excluded))
        {
            return false;
        }
    }
    if !saw_component {
        return false;
    }

    let key = path_key(&candidate.path);
    // Either direction overlaps: a child is already scanned by its existing
    // parent, and adding a new parent would rescan the existing child.
    !existing
        .iter()
        .any(|source| is_same_or_below(&key, source) || is_same_or_below(source, &key))
}

/// Case-insensitive path identity, including descendants. `path_key` joins
/// components with NUL, so a sentinel keeps `Media` from matching `Media2`.
fn is_same_or_below(key: &str, ancestor: &str) -> bool {
    key == ancestor
        || key
            .strip_prefix(ancestor)
            .is_some_and(|rest| rest.starts_with('\0'))
}

/// Collapse identical or nested paths, keeping the denser candidate. Ties
/// keep the earlier (parent) path; inputs are sorted by path key first.
fn dedupe_nested(candidates: &[&FolderCandidate]) -> Vec<bool> {
    let mut suppressed = vec![false; candidates.len()];
    for i in 0..candidates.len() {
        let inner = path_key(&candidates[i].path);
        for j in (i + 1)..candidates.len() {
            if suppressed[i] || suppressed[j] {
                continue;
            }
            let outer = path_key(&candidates[j].path);
            if !is_same_or_below(&outer, &inner) {
                continue;
            }
            if candidates[j].density() > candidates[i].density() {
                suppressed[i] = true;
                break;
            }
            suppressed[j] = true;
        }
    }
    suppressed
}

fn score_candidate(
    candidate: &FolderCandidate,
    max_density: f64,
    max_bytes: u64,
    oldest: Option<i64>,
    newest: Option<i64>,
) -> FolderSuggestion {
    let density = log_ratio(candidate.density(), max_density);
    let bytes = log_ratio(candidate.media_bytes as f64, max_bytes as f64);
    let recency = match (candidate.last_modified, oldest, newest) {
        (Some(at), Some(oldest), Some(newest)) if newest > oldest => {
            (at.clamp(oldest, newest) - oldest) as f64 / (newest - oldest) as f64
        }
        (Some(_), _, _) => 1.0,
        (None, _, _) => 0.0,
    };
    let (hint_bonus, hints) = name_hints(&candidate.path);
    let score =
        (DENSITY_WEIGHT * density + RECENCY_WEIGHT * recency + BYTES_WEIGHT * bytes + hint_bonus)
            .clamp(0.0, 1.0);

    let file_evidence =
        ((candidate.media_files as f64).ln_1p() / CONFIDENCE_FILE_SCALE.ln_1p()).min(1.0);
    let evidence = (0.6 * file_evidence
        + 0.3 * (hint_bonus / MAX_HINT_BONUS)
        + 0.1 * f64::from(candidate.last_modified.is_some()))
    .clamp(0.0, 1.0);

    let mut reasons = vec![format!("{} media files", candidate.media_files)];
    if candidate.media_bytes > 0 {
        reasons.push(format!("{} bytes of media", candidate.media_bytes));
    }
    for hint in hints {
        reasons.push(format!("name matches '{hint}'"));
    }
    if recency >= 0.5 && candidate.last_modified.is_some() {
        reasons.push("recently modified".to_owned());
    }
    reasons.truncate(MAX_REASONS);

    FolderSuggestion {
        path: candidate.path.clone(),
        score,
        confidence: (evidence * 100.0).round() as u8,
        reasons,
    }
}

/// Fraction of the maximum on a log scale, so one huge folder does not flatten
/// every other score. Equal maxima count as full evidence; zero means none.
fn log_ratio(value: f64, maximum: f64) -> f64 {
    if maximum <= 0.0 || value <= 0.0 {
        return 0.0;
    }
    (value.ln_1p() / maximum.ln_1p()).clamp(0.0, 1.0)
}

/// Whole-component name hints. Multiple hints are summed but capped.
fn name_hints(path: &Path) -> (f64, Vec<&'static str>) {
    let mut found: Vec<&'static str> = Vec::new();
    let mut bonus = 0.0;
    for component in path.components() {
        let name = component.as_os_str().to_string_lossy();
        for (label, aliases, weight) in NAME_HINTS {
            if found.contains(label) {
                continue;
            }
            let matched = name.split(|ch: char| !ch.is_alphanumeric()).any(|token| {
                aliases
                    .iter()
                    .any(|alias| token.eq_ignore_ascii_case(alias))
            });
            if matched {
                found.push(label);
                bonus += weight;
            }
        }
    }
    (bonus.min(MAX_HINT_BONUS), found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(
        path: impl Into<PathBuf>,
        media_files: u64,
        media_bytes: u64,
        depth: u32,
        modified: Option<i64>,
    ) -> FolderCandidate {
        FolderCandidate::new(path, media_files, media_bytes, depth, modified)
    }

    fn paths(suggestions: &[FolderSuggestion]) -> Vec<String> {
        suggestions
            .iter()
            .map(|suggestion| suggestion.path.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn ranking_prefers_density_recency_and_volume() {
        let candidates = vec![
            candidate(r"C:\Sparse", 4, 40, 4, Some(100)),
            candidate(r"C:\Mid", 50, 5_000, 5, Some(500)),
            candidate(r"C:\Dense", 200, 20_000, 2, Some(900)),
        ];
        let got = suggest_folders(&candidates, &[], MAX_SUGGESTIONS);
        assert_eq!(paths(&got), [r"C:\Dense", r"C:\Mid", r"C:\Sparse"]);
        assert!(got[0].score > got[1].score);
        assert!(got[1].score > got[2].score);
        assert!(got.iter().all(|suggestion| !suggestion.reasons.is_empty()));
        assert!(got.iter().all(|suggestion| suggestion.confidence <= 100));
    }

    #[test]
    fn name_hints_boost_otherwise_identical_folders() {
        let plain = candidate(r"C:\LibraryA", 20, 1_000, 2, Some(500));
        let named = candidate(r"C:\LibraryB\Movies", 20, 1_000, 2, Some(500));
        let got = suggest_folders(&[plain, named], &[], MAX_SUGGESTIONS);
        assert_eq!(paths(&got), [r"C:\LibraryB\Movies", r"C:\LibraryA"]);
        assert!(got[0]
            .reasons
            .iter()
            .any(|reason| reason == "name matches 'Movies'"));

        for (name, label) in [
            ("TV Shows", "TV"),
            ("Music", "Music"),
            ("Anime", "Anime"),
            ("Downloads", "Downloads"),
        ] {
            let path = format!(r"C:\Media\{name}");
            let folder = candidate(&path, 20, 1_000, 2, Some(500));
            let got = suggest_folders(&[folder], &[], MAX_SUGGESTIONS);
            assert!(
                got[0]
                    .reasons
                    .iter()
                    .any(|reason| reason == &format!("name matches '{label}'")),
                "{name} should match {label}: {:?}",
                got[0].reasons
            );
        }
    }

    #[test]
    fn nested_duplicates_keep_the_denser_side() {
        let child_wins = vec![
            candidate(r"C:\Media", 10, 1_000, 10, Some(500)),
            candidate(r"C:\Media\Movies", 100, 10_000, 2, Some(500)),
        ];
        assert_eq!(
            paths(&suggest_folders(&child_wins, &[], MAX_SUGGESTIONS)),
            [r"C:\Media\Movies"]
        );

        let parent_wins = vec![
            candidate(r"C:\Media", 100, 10_000, 2, Some(500)),
            candidate(r"C:\Media\Movies", 10, 1_000, 10, Some(500)),
        ];
        assert_eq!(
            paths(&suggest_folders(&parent_wins, &[], MAX_SUGGESTIONS)),
            [r"C:\Media"]
        );

        let tied = vec![
            candidate(r"C:\Media", 20, 2_000, 2, Some(500)),
            candidate(r"C:\Media\Movies", 20, 2_000, 2, Some(500)),
        ];
        assert_eq!(
            paths(&suggest_folders(&tied, &[], MAX_SUGGESTIONS)),
            [r"C:\Media"]
        );
    }

    #[test]
    fn identical_paths_collapse_to_one_suggestion() {
        let duplicates = vec![
            candidate(r"C:\Media", 3, 30, 1, None),
            candidate(r"C:\Media", 9, 90, 1, None),
        ];
        let got = suggest_folders(&duplicates, &[], MAX_SUGGESTIONS);
        assert_eq!(paths(&got), [r"C:\Media"]);
        assert_eq!(got[0].reasons[0], "9 media files");
    }

    #[test]
    fn existing_sources_exclude_exact_children_and_parents() {
        let existing = vec![PathBuf::from(r"C:\Lib\Movies"), PathBuf::from(r"C:\Other")];
        let candidates = vec![
            candidate(r"C:\Lib\Movies", 50, 500, 2, Some(500)),
            candidate(r"C:\Lib\Movies\Sub", 50, 500, 2, Some(500)),
            candidate(r"C:\Lib", 50, 500, 2, Some(500)),
            candidate(r"C:\Other\Music", 50, 500, 2, Some(500)),
            candidate(r"C:\Fresh", 50, 500, 2, Some(500)),
        ];
        assert_eq!(
            paths(&suggest_folders(&candidates, &existing, MAX_SUGGESTIONS)),
            [r"C:\Fresh"]
        );
    }

    #[test]
    fn system_app_temp_and_cache_dirs_are_excluded() {
        let candidates = vec![
            candidate(r"C:\Windows", 50, 500, 2, Some(500)),
            candidate(r"C:\Program Files\Media", 50, 500, 2, Some(500)),
            candidate(
                r"C:\Users\Me\AppData\Local\Temp\Movies",
                50,
                500,
                2,
                Some(500),
            ),
            candidate(r"D:\cache\Movies", 50, 500, 2, Some(500)),
            candidate(r"D:\src\node_modules\Movies", 50, 500, 2, Some(500)),
            candidate(r"D:\.git\Movies", 50, 500, 2, Some(500)),
            candidate(r"C:\$Recycle.Bin\Movies", 50, 500, 2, Some(500)),
            candidate(r"D:\Media\Movies", 50, 500, 2, Some(500)),
        ];
        assert_eq!(
            paths(&suggest_folders(&candidates, &[], MAX_SUGGESTIONS)),
            [r"D:\Media\Movies"]
        );
    }

    #[test]
    fn missing_read_only_and_empty_candidates_are_excluded() {
        let mut missing = candidate(r"C:\Missing", 50, 500, 2, Some(500));
        missing.exists = false;
        let mut read_only = candidate(r"C:\ReadOnly", 50, 500, 2, Some(500));
        read_only.writable = false;
        let empty = candidate(r"C:\Empty", 0, 0, 0, None);
        let relative = candidate("Media/Movies", 50, 500, 2, Some(500));
        let good = candidate(r"C:\Good", 50, 500, 2, Some(500));

        let got = suggest_folders(
            &[missing, read_only, empty, relative, good],
            &[],
            MAX_SUGGESTIONS,
        );
        assert_eq!(paths(&got), [r"C:\Good"]);
    }

    #[test]
    fn empty_input_has_no_suggestions() {
        assert!(suggest_folders(&[], &[], MAX_SUGGESTIONS).is_empty());
        assert!(suggest_folders(&[], &[PathBuf::from(r"C:\Media")], 3).is_empty());
        assert!(suggest_folders(&[candidate(r"C:\Empty", 0, 0, 0, None)], &[], 3).is_empty());
    }

    #[test]
    fn top_n_is_bounded_and_clamped() {
        let candidates: Vec<_> = (0..12)
            .map(|index| {
                candidate(
                    format!(r"C:\Lib{index}"),
                    index + 1,
                    (index + 1) * 10,
                    1,
                    Some(index as i64),
                )
            })
            .collect();
        assert_eq!(suggest_folders(&candidates, &[], 3).len(), 3);
        assert_eq!(suggest_folders(&candidates, &[], 0).len(), 0);
        assert_eq!(
            suggest_folders(&candidates, &[], MAX_SUGGESTIONS + 50).len(),
            MAX_SUGGESTIONS
        );
    }

    #[test]
    fn ranking_is_independent_of_input_order() {
        let candidates = vec![
            candidate(r"C:\A", 20, 2_000, 2, Some(300)),
            candidate(r"C:\B", 20, 2_000, 2, Some(300)),
            candidate(r"C:\C", 20, 2_000, 2, Some(300)),
        ];
        let mut reversed = candidates.clone();
        reversed.reverse();
        assert_eq!(
            suggest_folders(&candidates, &[], MAX_SUGGESTIONS),
            suggest_folders(&reversed, &[], MAX_SUGGESTIONS)
        );
    }
}

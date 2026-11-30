//! UI/DB-free library source management.
//!
//! Sources live in an in-memory [`SourceList`] with stable ids and deterministic
//! ordering. This module never touches GPUI, SQLite or the filesystem: it only
//! validates paths, filters them with simple wildcards and maps to the small
//! [`library_db`] DTOs. The extra fields (scan mode, patterns, language, last
//! scan, missing) stay in memory until a schema extends those DTOs.
//!
//! Removal is a soft delete: [`SourceList::remove`] hides a source but keeps its
//! entry and id, so historical references stay valid. Its library items must be
//! flagged missing by the worker, never deleted (ADR 0007). Re-adding the same
//! path revives the hidden entry with the same id.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};

use crate::library_db::{Source, SourceInput};
use crate::net_smb;
use crate::player::path_key;

/// Maximum number of characters in one include/exclude pattern.
pub const MAX_PATTERN_LEN: usize = 256;
/// Maximum number of characters in a preferred language tag.
pub const MAX_LANGUAGE_LEN: usize = 35;

pub type Result<T> = std::result::Result<T, SourceError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceError {
    EmptyPath,
    EmptyName,
    ControlCharacter(&'static str),
    RelativePath,
    DevicePath,
    UnsupportedUrl,
    Traversal,
    InvalidPath,
    InvalidPattern(String),
    InvalidLanguage,
    Duplicate { id: i64, path: PathBuf },
    NotFound(i64),
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPath => f.write_str("source path is empty"),
            Self::EmptyName => f.write_str("source name is empty"),
            Self::ControlCharacter(field) => write!(f, "{field} contains a control character"),
            Self::RelativePath => f.write_str("source path must be absolute"),
            Self::DevicePath => f.write_str("device paths are not valid library sources"),
            Self::UnsupportedUrl => {
                f.write_str("only local paths and UNC/network paths are allowed")
            }
            Self::Traversal => f.write_str("source path must not contain '..'"),
            Self::InvalidPath => f.write_str("invalid source path"),
            Self::InvalidPattern(pattern) => write!(f, "invalid source pattern: {pattern}"),
            Self::InvalidLanguage => f.write_str("invalid preferred metadata language"),
            Self::Duplicate { id, path } => {
                write!(f, "source {} already uses {}", id, path.display())
            }
            Self::NotFound(id) => write!(f, "no source with id {id}"),
        }
    }
}

impl std::error::Error for SourceError {}

/// Whether a source scans its whole subtree or just its immediate children.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ScanMode {
    #[default]
    Recursive,
    Folder,
}

/// User-editable fields of a source. Runtime state (`last_scan`, `missing`) is
/// intentionally not part of a draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceDraft {
    pub path: PathBuf,
    pub name: String,
    pub enabled: bool,
    pub mode: ScanMode,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub language: Option<String>,
}

impl Default for SourceDraft {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            name: String::new(),
            enabled: true,
            mode: ScanMode::Recursive,
            include: Vec::new(),
            exclude: Vec::new(),
            language: None,
        }
    }
}

impl SourceDraft {
    /// Build a draft from the persisted DTO. NULL/blank names fall back to the
    /// path display text so legacy rows remain editable.
    pub fn from_source_input(input: &SourceInput) -> Result<Self> {
        let path = normalize_path(Path::new(&input.path))?;
        let name = input
            .name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        check_text(&name, "name")?;
        Ok(Self {
            path,
            name,
            enabled: input.enabled,
            ..Self::default()
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceEntry {
    pub id: i64,
    pub path: PathBuf,
    /// Case-insensitive identity used for dedup and ordering.
    pub path_key: String,
    pub name: String,
    pub enabled: bool,
    pub mode: ScanMode,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub language: Option<String>,
    /// Unix seconds of the last completed scan, when one has happened.
    pub last_scan: Option<i64>,
    /// True when the last completed scan did not see this source.
    pub missing: bool,
}

impl SourceEntry {
    fn from_draft(id: i64, draft: SourceDraft, path: PathBuf) -> Self {
        Self {
            id,
            path_key: path_key(&path),
            path,
            name: draft.name,
            enabled: draft.enabled,
            mode: draft.mode,
            include: draft.include,
            exclude: draft.exclude,
            language: draft.language,
            last_scan: None,
            missing: false,
        }
    }

    /// Rebuild an entry from a persisted row, keeping its database id.
    pub fn from_source(source: &Source) -> Result<Self> {
        let draft = SourceDraft::from_source_input(&SourceInput {
            path: source.path.clone(),
            name: source.name.clone(),
            enabled: source.enabled,
        })?;
        let path = draft.path.clone();
        Ok(Self::from_draft(source.id, draft, path))
    }

    pub fn to_source_input(&self) -> SourceInput {
        self.into()
    }

    pub fn to_source(&self) -> Source {
        self.into()
    }

    /// True when `path` passes this source's include/exclude patterns. Empty
    /// include means "everything"; an exclude match always wins.
    pub fn accepts(&self, path: &Path) -> bool {
        let text = path.to_string_lossy();
        if self
            .exclude
            .iter()
            .any(|pattern| wildcard_match(pattern, &text))
        {
            return false;
        }
        self.include.is_empty()
            || self
                .include
                .iter()
                .any(|pattern| wildcard_match(pattern, &text))
    }
}

impl From<&SourceEntry> for SourceInput {
    fn from(entry: &SourceEntry) -> Self {
        Self {
            path: entry.path.to_string_lossy().into_owned(),
            name: Some(entry.name.clone()),
            enabled: entry.enabled,
        }
    }
}

impl From<&SourceEntry> for Source {
    fn from(entry: &SourceEntry) -> Self {
        Self {
            id: entry.id,
            path: entry.path.to_string_lossy().into_owned(),
            name: Some(entry.name.clone()),
            enabled: entry.enabled,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceList {
    entries: BTreeMap<i64, SourceEntry>,
    /// Soft-removed entries: retained for id stability, excluded from scans.
    hidden: BTreeSet<i64>,
    next_id: i64,
}

impl SourceList {
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            hidden: BTreeSet::new(),
            next_id: 1,
        }
    }

    /// Validate and add a source. Re-adding a hidden source with the same
    /// case-insensitive path key revives it and keeps its id.
    pub fn add(&mut self, draft: SourceDraft) -> Result<i64> {
        let path = validate(&draft)?;
        let key = path_key(&path);
        let existing = self
            .entries
            .iter()
            .find(|(_, entry)| entry.path_key == key)
            .map(|(id, _)| *id);
        if let Some(id) = existing {
            if self.hidden.contains(&id) {
                self.hidden.remove(&id);
                self.entries
                    .insert(id, SourceEntry::from_draft(id, draft, path));
                return Ok(id);
            }
            return Err(SourceError::Duplicate { id, path });
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.entries
            .insert(id, SourceEntry::from_draft(id, draft, path));
        Ok(id)
    }

    /// Edit a source in place; its id is unchanged.
    pub fn edit(&mut self, id: i64, draft: SourceDraft) -> Result<()> {
        let path = validate(&draft)?;
        let key = path_key(&path);
        if let Some((other, _)) = self
            .entries
            .iter()
            .find(|(other, entry)| **other != id && entry.path_key == key)
        {
            return Err(SourceError::Duplicate { id: *other, path });
        }
        let entry = self.entries.get_mut(&id).ok_or(SourceError::NotFound(id))?;
        *entry = SourceEntry::from_draft(id, draft, path);
        Ok(())
    }

    /// Soft removal. Returns true only when the source was previously visible.
    /// The entry and id survive; associated items are flagged missing, not deleted.
    pub fn remove(&mut self, id: i64) -> bool {
        self.entries.contains_key(&id) && self.hidden.insert(id)
    }

    pub fn set_enabled(&mut self, id: i64, enabled: bool) -> Result<()> {
        let entry = self.entries.get_mut(&id).ok_or(SourceError::NotFound(id))?;
        entry.enabled = enabled;
        Ok(())
    }

    pub fn get(&self, id: i64) -> Option<&SourceEntry> {
        self.entries.get(&id)
    }

    pub fn is_hidden(&self, id: i64) -> bool {
        self.hidden.contains(&id)
    }

    /// Visible sources sorted by case-insensitive path key, then id.
    pub fn visible(&self) -> Vec<&SourceEntry> {
        let mut entries: Vec<_> = self
            .entries
            .values()
            .filter(|entry| !self.hidden.contains(&entry.id))
            .collect();
        entries.sort_by(|a, b| sort_key(a).cmp(&sort_key(b)));
        entries
    }

    pub fn len(&self) -> usize {
        self.visible().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for SourceList {
    fn default() -> Self {
        Self::new()
    }
}

fn sort_key(entry: &SourceEntry) -> (&str, i64) {
    (&entry.path_key, entry.id)
}

/// State captured at one scheduling pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceSnapshot {
    entries: Vec<SourceEntry>,
}

impl SourceSnapshot {
    pub fn capture(list: &SourceList) -> Self {
        Self {
            entries: list.visible().into_iter().cloned().collect(),
        }
    }

    /// Enabled sources to (re)scan and ids to stop scanning, relative to this
    /// snapshot. Only scan-affecting fields cause a rescan; renames do not.
    pub fn diff(&self, current: &SourceList) -> SourceDiff {
        let before: BTreeMap<i64, &SourceEntry> =
            self.entries.iter().map(|entry| (entry.id, entry)).collect();
        let mut rescan = Vec::new();
        let mut stop = Vec::new();

        for entry in current.visible() {
            match before.get(&entry.id) {
                None => {
                    if entry.enabled {
                        rescan.push(entry.clone());
                    }
                }
                Some(old) => {
                    if entry.enabled && (!old.enabled || scan_fields_changed(old, entry)) {
                        rescan.push(entry.clone());
                    }
                }
            }
        }
        for old in &self.entries {
            match current.get(old.id) {
                None => stop.push(old.id),
                Some(now) => {
                    if current.is_hidden(old.id) || (old.enabled && !now.enabled) {
                        stop.push(old.id);
                    }
                }
            }
        }

        rescan.sort_by(|a, b| sort_key(a).cmp(&sort_key(b)));
        stop.sort_unstable();
        SourceDiff { rescan, stop }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceDiff {
    pub rescan: Vec<SourceEntry>,
    pub stop: Vec<i64>,
}

fn scan_fields_changed(a: &SourceEntry, b: &SourceEntry) -> bool {
    a.path_key != b.path_key
        || a.mode != b.mode
        || a.include != b.include
        || a.exclude != b.exclude
        || a.language != b.language
}

fn validate(draft: &SourceDraft) -> Result<PathBuf> {
    let path = normalize_path(&draft.path)?;
    check_text(&draft.name, "name")?;
    if draft.name.trim().is_empty() {
        return Err(SourceError::EmptyName);
    }
    for pattern in draft.include.iter().chain(&draft.exclude) {
        if pattern.trim().is_empty() || pattern.chars().count() > MAX_PATTERN_LEN {
            return Err(SourceError::InvalidPattern(pattern.clone()));
        }
        check_text(pattern, "pattern")?;
    }
    if let Some(language) = &draft.language {
        if language.trim().is_empty()
            || language.chars().count() > MAX_LANGUAGE_LEN
            || language.chars().any(char::is_whitespace)
        {
            return Err(SourceError::InvalidLanguage);
        }
        check_text(language, "language")?;
    }
    Ok(path)
}

fn check_text(text: &str, field: &'static str) -> Result<()> {
    if text.chars().any(char::is_control) {
        Err(SourceError::ControlCharacter(field))
    } else {
        Ok(())
    }
}

/// Accept an absolute local path, a conventional UNC path or an `smb://` URL.
/// Device namespaces, `..` escapes and non-SMB URLs are rejected.
fn normalize_path(path: &Path) -> Result<PathBuf> {
    let text = path.to_str().ok_or(SourceError::InvalidPath)?;
    if text.trim().is_empty() {
        return Err(SourceError::EmptyPath);
    }
    check_text(text, "path")?;
    if is_device_path(text) {
        return Err(SourceError::DevicePath);
    }
    if is_foreign_url(text) {
        return Err(SourceError::UnsupportedUrl);
    }
    if net_smb::is_smb_path(path) {
        return net_smb::normalize(path).map_err(|_| SourceError::InvalidPath);
    }
    if !path.is_absolute() {
        return Err(SourceError::RelativePath);
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => return Err(SourceError::Traversal),
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    if !normalized.is_absolute() {
        return Err(SourceError::RelativePath);
    }
    Ok(normalized)
}

fn is_device_path(text: &str) -> bool {
    text.starts_with(r"\\?\")
        || text.starts_with(r"\\.\")
        || text.starts_with("//?/")
        || text.starts_with("//./")
        || text.starts_with(r"\??\")
}

fn is_foreign_url(text: &str) -> bool {
    let Some((scheme, _)) = text.split_once("://") else {
        return false;
    };
    !scheme.eq_ignore_ascii_case("smb")
        && scheme
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
}

/// Match a path with `*` (any run) and `?` (one char), case-insensitively and
/// with both slash styles treated alike. No external glob dependency.
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = folded(pattern).chars().collect();
    let text: Vec<char> = folded(text).chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let mut star = None;
    let mut retry = 0usize;

    while t < text.len() {
        if let Some(&ch) = pattern.get(p) {
            if ch == '?' || ch == text[t] {
                p += 1;
                t += 1;
                continue;
            }
            if ch == '*' {
                star = Some(p);
                p += 1;
                retry = t;
                continue;
            }
        }
        if let Some(index) = star {
            p = index + 1;
            retry += 1;
            t = retry;
        } else {
            return false;
        }
    }
    while pattern.get(p) == Some(&'*') {
        p += 1;
    }
    p == pattern.len()
}

fn folded(text: &str) -> String {
    text.replace('\\', "/").to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(path: &str, name: &str) -> SourceDraft {
        SourceDraft {
            path: PathBuf::from(path),
            name: name.to_owned(),
            ..SourceDraft::default()
        }
    }

    #[test]
    fn validation_rejects_invalid_paths_names_and_patterns() {
        assert_eq!(
            validate(&draft("", "x")).unwrap_err(),
            SourceError::EmptyPath
        );
        assert_eq!(
            validate(&draft("Media", "x")).unwrap_err(),
            SourceError::RelativePath
        );
        assert_eq!(
            validate(&draft(r"\\?\C:\Media", "x")).unwrap_err(),
            SourceError::DevicePath
        );
        assert_eq!(
            validate(&draft(r"\\.\PhysicalDrive0", "x")).unwrap_err(),
            SourceError::DevicePath
        );
        assert_eq!(
            validate(&draft("http://server/share", "x")).unwrap_err(),
            SourceError::UnsupportedUrl
        );
        assert_eq!(
            validate(&draft(r"C:\Media\..\Secret", "x")).unwrap_err(),
            SourceError::Traversal
        );
        assert!(matches!(
            validate(&draft("C:\\Media\n", "x")),
            Err(SourceError::ControlCharacter("path"))
        ));
        assert_eq!(
            validate(&draft(r"C:\Media", "")).unwrap_err(),
            SourceError::EmptyName
        );
        assert!(matches!(
            validate(&draft(r"C:\Media", "bad\u{0001}name")),
            Err(SourceError::ControlCharacter("name"))
        ));

        let mut overlong = draft(r"C:\Media", "x");
        overlong.include = vec!["*".repeat(MAX_PATTERN_LEN + 1)];
        assert!(matches!(
            validate(&overlong),
            Err(SourceError::InvalidPattern(_))
        ));

        let mut control = draft(r"C:\Media", "x");
        control.exclude = vec!["bad\u{0000}pattern".to_owned()];
        assert!(matches!(
            validate(&control),
            Err(SourceError::ControlCharacter("pattern"))
        ));

        let mut language = draft(r"C:\Media", "x");
        language.language = Some("english (us)".to_owned());
        assert_eq!(
            validate(&language).unwrap_err(),
            SourceError::InvalidLanguage
        );
    }

    #[test]
    fn unc_and_smb_urls_normalize_to_the_same_path() {
        let unc = normalize_path(Path::new(r"\\Server\Share\.\Movies")).unwrap();
        assert_eq!(unc, PathBuf::from(r"\\Server\Share\Movies"));
        let url = normalize_path(Path::new("smb://Server/Share/Movies")).unwrap();
        assert_eq!(url, unc);
        assert_eq!(path_key(&unc), path_key(&url));

        let slashes = normalize_path(Path::new("//server/share/")).unwrap();
        assert_eq!(slashes, PathBuf::from(r"\\server\share"));
        assert_eq!(
            normalize_path(Path::new(r"\\?\UNC\server\share")).unwrap_err(),
            SourceError::DevicePath
        );
        assert!(normalize_path(Path::new(r"\\server")).is_err());
    }

    #[test]
    fn duplicate_paths_are_rejected_across_case_variants() {
        let mut list = SourceList::new();
        let local = list.add(draft(r"C:\Media\Movies", "Movies")).unwrap();
        assert_eq!(
            list.add(draft(r"c:\media\MOVIES", "Other")).unwrap_err(),
            SourceError::Duplicate {
                id: local,
                path: PathBuf::from(r"c:\media\MOVIES")
            }
        );

        let network = list.add(draft(r"\\Server\Share", "NAS")).unwrap();
        assert!(matches!(
            list.add(draft("smb://SERVER/share", "NAS again")),
            Err(SourceError::Duplicate { id, .. }) if id == network
        ));
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn include_exclude_patterns_match_simple_wildcards() {
        let entry = SourceEntry::from_draft(
            1,
            SourceDraft {
                include: vec!["*.mkv".to_owned(), "*.mp4".to_owned()],
                exclude: vec!["*sample*".to_owned()],
                ..draft(r"C:\Media", "Media")
            },
            PathBuf::from(r"C:\Media"),
        );
        assert!(entry.accepts(Path::new(r"C:\Media\Movie.mkv")));
        assert!(entry.accepts(Path::new("movie.MP4")));
        assert!(!entry.accepts(Path::new("Movie.avi")));
        assert!(!entry.accepts(Path::new("sample.mkv")));

        assert!(wildcard_match("ep??.mkv", "EP01.mkv"));
        assert!(!wildcard_match("ep??.mkv", "ep1.mkv"));
        assert!(wildcard_match("*", "anything/at/all"));

        let all =
            SourceEntry::from_draft(2, draft(r"C:\Media", "Media"), PathBuf::from(r"C:\Media"));
        assert!(all.accepts(Path::new("notes.txt")));
    }

    #[test]
    fn enable_disable_drive_the_snapshot_diff() {
        let mut list = SourceList::new();
        let id = list.add(draft(r"C:\Media", "Media")).unwrap();
        let enabled = SourceSnapshot::capture(&list);

        list.set_enabled(id, false).unwrap();
        assert_eq!(enabled.diff(&list).stop, vec![id]);
        assert!(enabled.diff(&list).rescan.is_empty());

        let disabled = SourceSnapshot::capture(&list);
        list.set_enabled(id, true).unwrap();
        let diff = disabled.diff(&list);
        assert_eq!(diff.rescan.len(), 1);
        assert_eq!(diff.rescan[0].id, id);
        assert!(diff.stop.is_empty());

        let current = SourceSnapshot::capture(&list);
        list.edit(
            id,
            SourceDraft {
                mode: ScanMode::Folder,
                ..draft(r"C:\Media", "Media")
            },
        )
        .unwrap();
        assert_eq!(current.diff(&list).rescan.len(), 1);
        assert_eq!(current.diff(&list).rescan[0].mode, ScanMode::Folder);
        assert!(current.diff(&list).stop.is_empty());
    }

    #[test]
    fn db_dto_mapping_roundtrips_ids_and_shared_fields() {
        let source = Source {
            id: 42,
            path: r"\\Server\Share\Media".to_owned(),
            name: Some("Media".to_owned()),
            enabled: true,
        };
        let entry = SourceEntry::from_source(&source).unwrap();
        assert_eq!(entry.id, 42);
        assert_eq!(entry.to_source(), source);
        let input = SourceInput {
            path: source.path.clone(),
            name: Some("Media".to_owned()),
            enabled: true,
        };
        assert_eq!(entry.to_source_input(), input);
        let rebuilt = SourceDraft::from_source_input(&input).unwrap();
        assert_eq!(rebuilt.path, entry.path);
        assert_eq!(rebuilt.name, entry.name);

        let legacy = Source {
            id: 7,
            path: r"C:\Media".to_owned(),
            name: None,
            enabled: false,
        };
        let legacy = SourceEntry::from_source(&legacy).unwrap();
        assert_eq!(legacy.id, 7);
        assert_eq!(legacy.name, r"C:\Media");
    }

    #[test]
    fn removal_hides_entries_and_readding_revives_their_id() {
        let mut list = SourceList::new();
        let id = list.add(draft(r"C:\Media", "Media")).unwrap();
        assert!(list.remove(id));
        assert!(list.get(id).is_some(), "removal keeps the entry");
        assert!(list.is_hidden(id));
        assert!(list.visible().is_empty());
        assert!(!list.remove(id));

        let hidden = SourceSnapshot::capture(&list);
        let revived = list.add(draft(r"c:\MEDIA", "Renamed")).unwrap();
        assert_eq!(revived, id);
        assert!(!list.is_hidden(id));
        assert_eq!(list.get(id).unwrap().name, "Renamed");
        assert_eq!(hidden.diff(&list).rescan.len(), 1);
    }

    #[test]
    fn ordering_is_deterministic_regardless_of_insertion_order() {
        let mut a = SourceList::new();
        let mut b = SourceList::new();
        a.add(draft(r"C:\Z", "Z")).unwrap();
        a.add(draft(r"\\Server\Share", "NAS")).unwrap();
        a.add(draft(r"C:\A", "A")).unwrap();
        b.add(draft(r"C:\A", "A")).unwrap();
        b.add(draft(r"C:\Z", "Z")).unwrap();
        b.add(draft(r"\\Server\Share", "NAS")).unwrap();

        let summarize = |list: &SourceList| -> Vec<(String, String)> {
            list.visible()
                .iter()
                .map(|entry| (entry.path_key.clone(), entry.name.clone()))
                .collect()
        };
        let ordered = summarize(&a);
        assert_eq!(ordered, summarize(&b));
        let mut sorted = ordered.clone();
        sorted.sort_by(|left, right| left.0.cmp(&right.0));
        assert_eq!(ordered, sorted);
    }

    #[test]
    fn ordering_and_sorting_use_case_insensitive_keys() {
        let mut list = SourceList::new();
        list.add(draft(r"D:\media", "d")).unwrap();
        list.add(draft(r"C:\Media", "c")).unwrap();
        let keys: Vec<String> = list.visible().iter().map(|e| e.path_key.clone()).collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
    }

    #[test]
    fn ordering_is_stable_when_sources_are_hidden() {
        let mut list = SourceList::new();
        let first = list.add(draft(r"C:\Z", "Z")).unwrap();
        list.add(draft(r"C:\A", "A")).unwrap();
        list.remove(first);
        let remaining: Vec<&str> = list.visible().iter().map(|e| e.name.as_str()).collect();
        assert_eq!(remaining, vec!["A"]);
    }
}

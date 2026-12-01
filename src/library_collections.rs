//! Pure custom-collections model for the library.
//!
//! Collections hold ordered manual paths and may carry a smart rule that is
//! evaluated against caller-supplied metadata ([`SmartMetadata`]). Nothing here
//! reads the disk, writes a database or touches GPUI: callers own scanning,
//! playback, watch state and persistence.
//!
//! Item identity is [`player::path_key`], so a move or a casing change does not
//! create a second membership. The same path may belong to many collections.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::library::{LibraryItem, LocalMetadata, MediaKind};
use crate::player::path_key;

pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_NAME_LEN: usize = 120;
pub const MAX_DETAIL_LEN: usize = 2000;
pub const MAX_SHORT_LEN: usize = 32;
pub const MAX_COLLECTIONS: usize = 128;
pub const MAX_ITEMS_PER_COLLECTION: usize = 2000;
pub const MAX_RULE_TERMS: usize = 32;
pub const MAX_JSON_BYTES: usize = 32 * 1024 * 1024;

const MIN_YEAR: u32 = 1888;
const MAX_YEAR: u32 = 2100;

/// What a smart rule filters on. `Other` matches items that are neither movies
/// nor episodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SmartKind {
    #[default]
    Any,
    Movie,
    Episode,
    Other,
}

/// All set constraints must hold (AND). A missing value never satisfies a
/// constraint that asks for one: an undated item does not match a year range,
/// and an unplayed item does not match a played-after cutoff.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmartRule {
    pub kind: SmartKind,
    /// Inclusive lower year bound.
    pub year_from: Option<u32>,
    /// Inclusive upper year bound.
    pub year_to: Option<u32>,
    /// Any of these genres matches (case-insensitive).
    pub genres: Vec<String>,
    /// All of these case-insensitive substrings must appear in the title or
    /// show title.
    pub title_tokens: Vec<String>,
    pub watched: Option<bool>,
    /// Inclusive Unix-seconds lower bound on when the item was added.
    pub added_after: Option<u64>,
    /// Inclusive Unix-seconds lower bound on the last play time.
    pub played_after: Option<u64>,
}

impl SmartRule {
    pub fn validate(&self) -> Result<(), String> {
        for (label, value) in [("year_from", self.year_from), ("year_to", self.year_to)] {
            if let Some(year) = value {
                if !(MIN_YEAR..=MAX_YEAR).contains(&year) {
                    return Err(format!("{label} is outside {MIN_YEAR}..={MAX_YEAR}"));
                }
            }
        }
        if let (Some(from), Some(to)) = (self.year_from, self.year_to) {
            if from > to {
                return Err("year_from must not exceed year_to".into());
            }
        }
        check_terms(&self.genres, "genre")?;
        check_terms(&self.title_tokens, "title token")?;
        Ok(())
    }

    /// Pure membership test over metadata supplied by the caller.
    pub fn matches(&self, meta: &SmartMetadata) -> bool {
        let kind_ok = match self.kind {
            SmartKind::Any => true,
            SmartKind::Movie => meta.kind == MediaKind::Movie,
            SmartKind::Episode => meta.kind == MediaKind::Episode,
            SmartKind::Other => meta.kind == MediaKind::Other,
        };
        if !kind_ok || self.watched.is_some_and(|watched| watched != meta.watched) {
            return false;
        }

        let year_ok = match (self.year_from, self.year_to) {
            (None, None) => true,
            _ => meta.year.is_some_and(|year| {
                self.year_from.is_none_or(|from| year >= from)
                    && self.year_to.is_none_or(|to| year <= to)
            }),
        };
        if !year_ok {
            return false;
        }
        if self
            .added_after
            .is_some_and(|after| meta.added.is_none_or(|added| added < after))
            || self
                .played_after
                .is_some_and(|after| meta.last_played.is_none_or(|played| played < after))
        {
            return false;
        }

        if !self.genres.is_empty() {
            let available: Vec<String> = meta
                .genres
                .iter()
                .map(|genre| genre.to_lowercase())
                .collect();
            if !self.genres.iter().all(|wanted| {
                available
                    .iter()
                    .any(|genre| genre == &wanted.to_lowercase())
            }) {
                return false;
            }
        }
        if !self.title_tokens.is_empty() {
            let title = format!(
                "{} {}",
                meta.title.as_deref().unwrap_or(""),
                meta.show_title.as_deref().unwrap_or("")
            )
            .to_lowercase();
            if !self
                .title_tokens
                .iter()
                .all(|token| title.contains(&token.to_lowercase()))
            {
                return false;
            }
        }
        true
    }
}

/// Supplied by the caller at evaluation time; watch state and timestamps are
/// deliberately not looked up here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmartMetadata {
    pub path: PathBuf,
    pub kind: MediaKind,
    pub title: Option<String>,
    pub show_title: Option<String>,
    pub year: Option<u32>,
    pub genres: Vec<String>,
    pub watched: bool,
    pub added: Option<u64>,
    pub last_played: Option<u64>,
}

impl SmartMetadata {
    pub fn from_library(
        item: &LibraryItem,
        watched: bool,
        added: Option<u64>,
        last_played: Option<u64>,
    ) -> Self {
        let LocalMetadata {
            title,
            show_title,
            year,
            genres,
            ..
        } = &item.metadata;
        Self {
            path: item.path.clone(),
            kind: item.kind,
            title: title.clone(),
            show_title: show_title.clone(),
            year: *year,
            genres: genres.clone(),
            watched,
            added,
            last_played,
        }
    }
}

/// One named collection. `color` and `tag` are bounded display labels; neither
/// is interpreted by this module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Collection {
    pub id: u64,
    pub name: String,
    pub description: String,
    pub color: String,
    pub tag: String,
    /// Manual membership in display order, deduplicated by `path_key`.
    pub items: Vec<PathBuf>,
    pub smart_rule: Option<SmartRule>,
}

/// How an incoming collection whose name is already in use is handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergePolicy {
    /// Keep both, renaming the incoming collection.
    Rename,
    /// Append the incoming items to the existing collection and keep its
    /// metadata, adopting the rule only when the existing one has none.
    Merge,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub added: usize,
    pub merged: usize,
    pub renamed: usize,
}

/// The whole store. Serializes directly to the export format; IDs stay stable
/// across rename, reorder and export/import.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionLibrary {
    pub schema_version: u32,
    pub collections: Vec<Collection>,
    pub next_id: u64,
}

impl Default for CollectionLibrary {
    fn default() -> Self {
        Self::new()
    }
}

impl CollectionLibrary {
    pub fn new() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            collections: Vec::new(),
            next_id: 1,
        }
    }

    pub fn collections(&self) -> &[Collection] {
        &self.collections
    }

    pub fn get(&self, id: u64) -> Option<&Collection> {
        self.collections
            .iter()
            .find(|collection| collection.id == id)
    }

    pub fn find_by_name(&self, name: &str) -> Option<&Collection> {
        let key = name_key(name);
        self.collections
            .iter()
            .find(|collection| name_key(&collection.name) == key)
    }

    /// Names are unique, case-insensitively, within a library.
    pub fn create(
        &mut self,
        name: &str,
        description: &str,
        color: &str,
        tag: &str,
    ) -> Result<u64, String> {
        let name = clean_text(name, "collection name", MAX_NAME_LEN)?;
        if self.find_by_name(&name).is_some() {
            return Err(format!("collection name already exists: {name}"));
        }
        if self.collections.len() >= MAX_COLLECTIONS {
            return Err(format!("collection limit of {MAX_COLLECTIONS} reached"));
        }
        let collection = Collection {
            id: self.allocate_id()?,
            name,
            description: clean_optional(description, "description", MAX_DETAIL_LEN)?,
            color: clean_optional(color, "color", MAX_SHORT_LEN)?,
            tag: clean_optional(tag, "tag", MAX_SHORT_LEN)?,
            items: Vec::new(),
            smart_rule: None,
        };
        let id = collection.id;
        self.collections.push(collection);
        Ok(id)
    }

    pub fn rename(&mut self, id: u64, name: &str) -> Result<(), String> {
        let name = clean_text(name, "collection name", MAX_NAME_LEN)?;
        if self
            .collections
            .iter()
            .any(|collection| collection.id != id && name_key(&collection.name) == name_key(&name))
        {
            return Err(format!("collection name already exists: {name}"));
        }
        self.collection_mut(id)?.name = name;
        Ok(())
    }

    pub fn set_details(
        &mut self,
        id: u64,
        description: &str,
        color: &str,
        tag: &str,
    ) -> Result<(), String> {
        let description = clean_optional(description, "description", MAX_DETAIL_LEN)?;
        let color = clean_optional(color, "color", MAX_SHORT_LEN)?;
        let tag = clean_optional(tag, "tag", MAX_SHORT_LEN)?;
        let collection = self.collection_mut(id)?;
        collection.description = description;
        collection.color = color;
        collection.tag = tag;
        Ok(())
    }

    pub fn set_smart_rule(&mut self, id: u64, rule: Option<SmartRule>) -> Result<(), String> {
        if let Some(rule) = &rule {
            rule.validate()?;
        }
        self.collection_mut(id)?.smart_rule = rule;
        Ok(())
    }

    pub fn delete(&mut self, id: u64) -> Option<Collection> {
        let index = self
            .collections
            .iter()
            .position(|collection| collection.id == id)?;
        Some(self.collections.remove(index))
    }

    /// Copy with a fresh ID and a unique name; membership order and rule are
    /// preserved.
    pub fn duplicate(&mut self, id: u64) -> Result<u64, String> {
        if self.collections.len() >= MAX_COLLECTIONS {
            return Err(format!("collection limit of {MAX_COLLECTIONS} reached"));
        }
        let source = self
            .get(id)
            .ok_or_else(|| format!("unknown collection: {id}"))?;
        let preferred: String = format!("{} Copy", source.name)
            .chars()
            .take(MAX_NAME_LEN)
            .collect();
        let mut copy = source.clone();
        copy.id = self.allocate_id()?;
        copy.name = self.unique_name(&preferred, None);
        let new_id = copy.id;
        self.collections.push(copy);
        Ok(new_id)
    }

    /// Returns `true` when the path was added, `false` when it was already a
    /// member. Paths are compared with `path_key`, so casing and separators do
    /// not create duplicates.
    pub fn add_item(&mut self, id: u64, path: impl Into<PathBuf>) -> Result<bool, String> {
        let collection = self.collection_mut(id)?;
        push_item(collection, path.into())
    }

    /// Remove by identity, not by exact path text. Returns `true` if removed.
    pub fn remove_item(&mut self, id: u64, path: &Path) -> bool {
        let Some(collection) = self
            .collections
            .iter_mut()
            .find(|collection| collection.id == id)
        else {
            return false;
        };
        let key = path_key(path);
        let Some(index) = collection
            .items
            .iter()
            .position(|item| path_key(item) == key)
        else {
            return false;
        };
        collection.items.remove(index);
        true
    }

    /// Move the item at `from` to `to`, shifting the others to keep a valid
    /// order. Both indices are checked.
    pub fn reorder_item(&mut self, id: u64, from: usize, to: usize) -> Result<(), String> {
        let collection = self.collection_mut(id)?;
        if from >= collection.items.len() || to >= collection.items.len() {
            return Err(format!(
                "reorder indices {from}->{to} outside {} items",
                collection.items.len()
            ));
        }
        let item = collection.items.remove(from);
        collection.items.insert(to, item);
        Ok(())
    }

    pub fn contains(&self, id: u64, path: &Path) -> bool {
        let key = path_key(path);
        self.get(id)
            .is_some_and(|collection| collection.items.iter().any(|item| path_key(item) == key))
    }

    /// Smart membership for one collection. `None` means the id is unknown;
    /// `Some(false)` means manual or non-matching.
    pub fn smart_matches(&self, id: u64, meta: &SmartMetadata) -> Option<bool> {
        self.get(id).map(|collection| {
            collection
                .smart_rule
                .as_ref()
                .is_some_and(|rule| rule.matches(meta))
        })
    }

    pub fn export_json(&self) -> Result<String, String> {
        self.validate()?;
        serde_json::to_string_pretty(self)
            .map_err(|error| format!("serialize collections: {error}"))
    }

    /// Strict parse: bad JSON, a wrong schema version, oversized input,
    /// non-canonical text, duplicate IDs/names and out-of-bounds values are
    /// all rejected rather than partially restored.
    pub fn parse(json: &str) -> Result<Self, String> {
        if json.len() > MAX_JSON_BYTES {
            return Err(format!(
                "collection JSON exceeds the {MAX_JSON_BYTES}-byte limit"
            ));
        }
        let library: Self = serde_json::from_str(json)
            .map_err(|error| format!("invalid collection JSON: {error}"))?;
        library.validate()?;
        Ok(library)
    }

    /// Parse and merge into this library. Parsing happens first, so a corrupt
    /// export cannot partially modify the collection set.
    pub fn import_json(&mut self, json: &str, policy: MergePolicy) -> Result<ImportReport, String> {
        let incoming = Self::parse(json)?;
        self.merge(incoming, policy)
    }

    fn merge(&mut self, incoming: Self, policy: MergePolicy) -> Result<ImportReport, String> {
        let mut report = ImportReport::default();
        for mut collection in incoming.collections {
            let existing = self
                .collections
                .iter()
                .position(|item| name_key(&item.name) == name_key(&collection.name));
            if let (Some(index), MergePolicy::Merge) = (existing, policy) {
                let target = &mut self.collections[index];
                for path in collection.items {
                    push_item(target, path)?;
                }
                if target.smart_rule.is_none() {
                    target.smart_rule = collection.smart_rule.take();
                }
                report.merged += 1;
                continue;
            }
            if self.collections.len() >= MAX_COLLECTIONS {
                return Err(format!("collection limit of {MAX_COLLECTIONS} reached"));
            }
            if existing.is_some() {
                collection.name = self.unique_name(&collection.name, None);
                report.renamed += 1;
            }
            collection.id = self.allocate_id()?;
            self.collections.push(collection);
            report.added += 1;
        }
        Ok(report)
    }

    fn validate(&self) -> Result<(), String> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(format!(
                "unsupported collection schema {} (expected {SCHEMA_VERSION})",
                self.schema_version
            ));
        }
        if self.collections.len() > MAX_COLLECTIONS {
            return Err(format!(
                "collection count exceeds the {MAX_COLLECTIONS}-collection limit"
            ));
        }
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        let mut max_id = 0u64;
        for collection in &self.collections {
            if !ids.insert(collection.id) {
                return Err(format!("duplicate collection id: {}", collection.id));
            }
            max_id = max_id.max(collection.id);
            if collection.id == 0 {
                return Err("collection ids must be positive".into());
            }
            check_clean(&collection.name, "collection name", MAX_NAME_LEN, true)?;
            if !names.insert(name_key(&collection.name)) {
                return Err(format!("duplicate collection name: {}", collection.name));
            }
            check_clean(
                &collection.description,
                "description",
                MAX_DETAIL_LEN,
                false,
            )?;
            check_clean(&collection.color, "color", MAX_SHORT_LEN, false)?;
            check_clean(&collection.tag, "tag", MAX_SHORT_LEN, false)?;
            if collection.items.len() > MAX_ITEMS_PER_COLLECTION {
                return Err(format!(
                    "collection {} exceeds the {MAX_ITEMS_PER_COLLECTION}-item limit",
                    collection.id
                ));
            }
            let mut paths = HashSet::new();
            for path in &collection.items {
                if path.as_os_str().is_empty() {
                    return Err("item path must not be empty".into());
                }
                if !paths.insert(path_key(path)) {
                    return Err("duplicate collection item".into());
                }
            }
            if let Some(rule) = &collection.smart_rule {
                rule.validate()?;
            }
        }
        if self.next_id <= max_id {
            return Err("next_id must be greater than every collection id".into());
        }
        Ok(())
    }

    fn collection_mut(&mut self, id: u64) -> Result<&mut Collection, String> {
        self.collections
            .iter_mut()
            .find(|collection| collection.id == id)
            .ok_or_else(|| format!("unknown collection: {id}"))
    }

    fn allocate_id(&mut self) -> Result<u64, String> {
        let id = self.next_id;
        self.next_id = id
            .checked_add(1)
            .ok_or_else(|| "collection id space exhausted".to_owned())?;
        Ok(id)
    }

    fn unique_name(&self, preferred: &str, ignore: Option<u64>) -> String {
        let taken = |name: &str| {
            self.collections.iter().any(|collection| {
                Some(collection.id) != ignore && name_key(&collection.name) == name_key(name)
            })
        };
        if !taken(preferred) {
            return preferred.to_owned();
        }
        for number in 2..=u32::MAX {
            let suffix = format!(" ({number})");
            let keep = MAX_NAME_LEN.saturating_sub(suffix.chars().count());
            let base: String = preferred.chars().take(keep).collect();
            let candidate = format!("{base}{suffix}");
            if !taken(&candidate) {
                return candidate;
            }
        }
        preferred.to_owned()
    }
}

fn push_item(collection: &mut Collection, path: PathBuf) -> Result<bool, String> {
    if path.as_os_str().is_empty() {
        return Err("item path must not be empty".into());
    }
    let key = path_key(&path);
    if collection.items.iter().any(|item| path_key(item) == key) {
        return Ok(false);
    }
    if collection.items.len() >= MAX_ITEMS_PER_COLLECTION {
        return Err(format!(
            "collection is full ({MAX_ITEMS_PER_COLLECTION} items)"
        ));
    }
    collection.items.push(path);
    Ok(true)
}

fn name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn clean_text(value: &str, label: &str, max: usize) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    check_clean(trimmed, label, max, true)?;
    Ok(trimmed.to_owned())
}

fn clean_optional(value: &str, label: &str, max: usize) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    check_clean(trimmed, label, max, true)?;
    Ok(trimmed.to_owned())
}

fn check_clean(value: &str, label: &str, max: usize, required: bool) -> Result<(), String> {
    if required && value.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if value.chars().any(char::is_control) {
        return Err(format!("{label} must not contain control characters"));
    }
    let length = value.chars().count();
    if length > max {
        return Err(format!("{label} exceeds the {max}-character limit"));
    }
    Ok(())
}

fn check_terms(terms: &[String], label: &str) -> Result<(), String> {
    if terms.len() > MAX_RULE_TERMS {
        return Err(format!(
            "{label} count exceeds the {MAX_RULE_TERMS}-term limit"
        ));
    }
    for term in terms {
        if clean_text(term, label, MAX_SHORT_LEN)? != *term {
            return Err(format!("{label} must be trimmed"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn item(path: &str, kind: MediaKind, title: &str, year: Option<u32>) -> LibraryItem {
        LibraryItem {
            path: PathBuf::from(path),
            kind,
            metadata: LocalMetadata {
                title: Some(title.into()),
                year,
                genres: vec!["Drama".into(), "Sci-Fi".into()],
                ..Default::default()
            },
            metadata_issue: None,
            sidecars: Default::default(),
        }
    }

    fn meta(
        path: &str,
        kind: MediaKind,
        title: &str,
        year: Option<u32>,
        watched: bool,
        added: Option<u64>,
        played: Option<u64>,
    ) -> SmartMetadata {
        SmartMetadata::from_library(&item(path, kind, title, year), watched, added, played)
    }

    fn library_with(n: usize) -> CollectionLibrary {
        let mut library = CollectionLibrary::new();
        for i in 0..n {
            library
                .create(&format!("Collection {i}"), "", "", "")
                .unwrap();
        }
        library
    }

    #[test]
    fn crud_rename_duplicate_and_delete_keep_stable_ids() {
        let mut library = CollectionLibrary::new();
        let first = library
            .create("Favorites", "Nice", "#ff0000", "fav")
            .unwrap();
        let second = library.create("Watchlist", "", "", "").unwrap();
        assert_eq!(library.get(first).unwrap().description, "Nice");
        assert_eq!(library.get(first).unwrap().color, "#ff0000");
        assert_eq!(library.get(first).unwrap().tag, "fav");

        library.rename(first, "Top picks").unwrap();
        assert_eq!(library.find_by_name("top picks").unwrap().id, first);
        assert!(library.rename(first, "WATCHLIST").is_err());
        assert!(library.rename(999, "Other").is_err());

        library
            .set_details(first, "Updated", "blue", "star")
            .unwrap();
        assert_eq!(library.get(first).unwrap().tag, "star");

        let copy = library.duplicate(first).unwrap();
        assert_ne!(copy, first);
        assert_eq!(library.get(copy).unwrap().name, "Top picks Copy");
        assert_eq!(library.get(first).unwrap().name, "Top picks");
        assert!(library.delete(first).is_some());
        assert!(library.delete(first).is_none());
        assert_eq!(library.get(second).unwrap().id, second);
    }

    #[test]
    fn add_remove_reorder_preserve_order_and_reject_bad_indices() {
        let mut library = library_with(1);
        let id = library.collections()[0].id;
        for name in ["a.mkv", "b.mkv", "c.mkv"] {
            assert!(library.add_item(id, PathBuf::from(name)).unwrap());
        }
        let paths: Vec<_> = library
            .get(id)
            .unwrap()
            .items
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        assert_eq!(paths, vec!["a.mkv", "b.mkv", "c.mkv"]);

        library.reorder_item(id, 0, 2).unwrap();
        let paths: Vec<_> = library
            .get(id)
            .unwrap()
            .items
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        assert_eq!(paths, vec!["b.mkv", "c.mkv", "a.mkv"]);
        assert!(library.reorder_item(id, 0, 3).is_err());
        assert!(library.reorder_item(id, 3, 0).is_err());

        assert!(library.remove_item(id, Path::new("b.mkv")));
        assert!(!library.remove_item(id, Path::new("b.mkv")));
        assert!(!library.remove_item(999, Path::new("a.mkv")));
        assert_eq!(library.get(id).unwrap().items.len(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn path_key_dedupe_and_multiple_membership() {
        let mut library = library_with(2);
        let [first, second] = [library.collections()[0].id, library.collections()[1].id];
        assert!(library.add_item(first, r"C:\Lib\Movie.MKV").unwrap());
        assert!(!library.add_item(first, r"c:/lib/movie.mkv").unwrap());
        assert_eq!(library.get(first).unwrap().items.len(), 1);
        assert!(library.contains(first, Path::new(r"C:/LIB/MOVIE.MKV")));

        assert!(library.add_item(second, r"C:\Lib\Movie.MKV").unwrap());
        assert_eq!(library.get(second).unwrap().items.len(), 1);
        assert!(library.remove_item(first, Path::new(r"C:\Lib\Movie.MKV")));
        assert_eq!(library.get(second).unwrap().items.len(), 1);
    }

    #[test]
    fn dedupe_and_multiple_membership_by_path_key() {
        let mut library = library_with(2);
        let [first, second] = [library.collections()[0].id, library.collections()[1].id];
        assert!(library.add_item(first, "media/Movie.mkv").unwrap());
        assert!(!library.add_item(first, "media/Movie.mkv").unwrap());
        assert_eq!(library.get(first).unwrap().items.len(), 1);
        assert!(library.contains(first, Path::new("media/Movie.mkv")));

        assert!(library.add_item(second, "media/Movie.mkv").unwrap());
        assert_eq!(library.get(second).unwrap().items.len(), 1);
        assert!(library.remove_item(first, Path::new("media/Movie.mkv")));
        assert_eq!(library.get(second).unwrap().items.len(), 1);
    }

    #[test]
    fn smart_rules_evaluate_all_supplied_criteria() {
        let rule = SmartRule {
            kind: SmartKind::Movie,
            year_from: Some(2000),
            year_to: Some(2020),
            genres: vec!["drama".into()],
            title_tokens: vec!["arrival".into()],
            watched: Some(false),
            added_after: Some(100),
            played_after: Some(200),
        };
        rule.validate().unwrap();
        let matching = meta(
            "arrival.mkv",
            MediaKind::Movie,
            "Arrival",
            Some(2016),
            false,
            Some(150),
            Some(250),
        );
        assert!(rule.matches(&matching));
        assert!(!rule.matches(&meta(
            "arrival.mkv",
            MediaKind::Episode,
            "Arrival",
            Some(2016),
            false,
            Some(150),
            Some(250),
        )));
        assert!(!rule.matches(&meta(
            "arrival.mkv",
            MediaKind::Movie,
            "Arrival",
            None,
            false,
            Some(150),
            Some(250),
        )));
        assert!(!rule.matches(&meta(
            "arrival.mkv",
            MediaKind::Movie,
            "Arrival",
            Some(2016),
            true,
            Some(150),
            Some(250),
        )));
        assert!(!rule.matches(&meta(
            "arrival.mkv",
            MediaKind::Movie,
            "Arrival",
            Some(2016),
            false,
            Some(99),
            Some(250),
        )));
        assert!(!rule.matches(&meta(
            "arrival.mkv",
            MediaKind::Movie,
            "Arrival",
            Some(2016),
            false,
            Some(150),
            None,
        )));
        assert!(!rule.matches(&meta(
            "other.mkv",
            MediaKind::Movie,
            "Other",
            Some(2016),
            false,
            Some(150),
            Some(250),
        )));
        assert!(!rule.matches(&meta(
            "arrival.mkv",
            MediaKind::Movie,
            "Arrival",
            Some(1999),
            false,
            Some(150),
            Some(250),
        )));

        let mut library = library_with(1);
        let id = library.collections()[0].id;
        library.set_smart_rule(id, Some(rule.clone())).unwrap();
        assert_eq!(library.smart_matches(id, &matching), Some(true));
        assert_eq!(library.smart_matches(999, &matching), None);
        library.set_smart_rule(id, None).unwrap();
        assert_eq!(library.smart_matches(id, &matching), Some(false));

        let mut invalid = SmartRule {
            year_from: Some(2020),
            year_to: Some(1999),
            ..Default::default()
        };
        assert!(invalid.validate().is_err());
        assert!(library.set_smart_rule(id, Some(invalid.clone())).is_err());
        invalid.year_to = Some(2200);
        assert!(invalid.validate().is_err());
        invalid.year_from = None;
        invalid.year_to = None;
        invalid.genres = vec![" ".into()];
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn export_import_roundtrip_preserves_everything() {
        let mut library = library_with(2);
        let id = library.collections()[0].id;
        library.add_item(id, "a.mkv").unwrap();
        library.add_item(id, "b.mkv").unwrap();
        library.reorder_item(id, 1, 0).unwrap();
        library
            .set_smart_rule(
                id,
                Some(SmartRule {
                    kind: SmartKind::Episode,
                    year_from: Some(1990),
                    genres: vec!["Drama".into()],
                    ..Default::default()
                }),
            )
            .unwrap();
        library.rename(id, "Smart").unwrap();

        let json = library.export_json().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json).unwrap()["schema_version"],
            SCHEMA_VERSION
        );
        let restored = CollectionLibrary::parse(&json).unwrap();
        assert_eq!(restored, library);

        let mut fresh = CollectionLibrary::new();
        let report = fresh.import_json(&json, MergePolicy::Rename).unwrap();
        assert_eq!(
            report,
            ImportReport {
                added: 2,
                merged: 0,
                renamed: 0
            }
        );
        assert_eq!(fresh.collections()[0].id, id);
    }

    #[test]
    fn import_merges_or_renames_duplicate_names() {
        let mut library = library_with(1);
        let id = library.collections()[0].id;
        library.add_item(id, "a.mkv").unwrap();

        let mut incoming = library_with(1);
        let incoming_id = incoming.collections()[0].id;
        incoming.rename(incoming_id, "COLLECTION 0").unwrap();
        incoming.add_item(incoming_id, "b.mkv").unwrap();
        incoming.add_item(incoming_id, "a.mkv").unwrap();
        let json = incoming.export_json().unwrap();

        let report = library.import_json(&json, MergePolicy::Merge).unwrap();
        assert_eq!(
            report,
            ImportReport {
                added: 0,
                merged: 1,
                renamed: 0
            }
        );
        assert_eq!(library.collections().len(), 1);
        let items: Vec<_> = library
            .get(id)
            .unwrap()
            .items
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(items, vec!["a.mkv", "b.mkv"]);

        let report = library.import_json(&json, MergePolicy::Rename).unwrap();
        assert_eq!(
            report,
            ImportReport {
                added: 1,
                merged: 0,
                renamed: 1
            }
        );
        assert_eq!(library.collections().len(), 2);
        assert_eq!(library.collections()[1].name, "COLLECTION 0 (2)");
        assert_ne!(library.collections()[1].id, incoming_id);
    }

    #[test]
    fn corrupt_and_oversized_json_is_rejected() {
        let library = library_with(1);
        let good = library.export_json().unwrap();
        let value: serde_json::Value = serde_json::from_str(&good).unwrap();

        assert!(CollectionLibrary::parse("{not json").is_err());
        assert!(CollectionLibrary::parse("").is_err());
        assert!(CollectionLibrary::parse(&" ".repeat(MAX_JSON_BYTES + 1)).is_err());
        assert!(CollectionLibrary::parse("null").is_err());

        let mut bad = value.clone();
        bad["schema_version"] = json!(99);
        assert!(CollectionLibrary::parse(&bad.to_string())
            .unwrap_err()
            .contains("unsupported collection schema"));

        let mut bad = value.clone();
        bad["collections"][0]["name"] = json!("Bad\u{0001}Name");
        assert!(CollectionLibrary::parse(&bad.to_string()).is_err());

        let mut bad = value.clone();
        bad["collections"][0]["items"] = json!(["a.mkv", "a.mkv"]);
        assert!(CollectionLibrary::parse(&bad.to_string()).is_err());

        let mut bad = value.clone();
        bad["collections"][0]["id"] = json!(999);
        bad["next_id"] = json!(2);
        assert!(CollectionLibrary::parse(&bad.to_string()).is_err());

        let mut bad = value.clone();
        bad["unexpected"] = json!(true);
        assert!(CollectionLibrary::parse(&bad.to_string()).is_err());

        let mut target = library.clone();
        assert!(target.import_json("{not json", MergePolicy::Merge).is_err());
        assert_eq!(target, library);
    }

    #[test]
    fn names_details_items_and_rules_are_bounded() {
        let mut library = library_with(MAX_COLLECTIONS);
        assert!(library.create("One too many", "", "", "").is_err());

        assert!(library
            .create(&"x".repeat(MAX_NAME_LEN + 1), "", "", "")
            .is_err());
        assert!(library.create("Bad\u{0007}Name", "", "", "").is_err());
        assert!(library.create("   ", "", "", "").is_err());
        assert!(library
            .create("Valid", &"d".repeat(MAX_DETAIL_LEN + 1), "", "")
            .is_err());
        assert!(library
            .create("Valid", "", "", &"t".repeat(MAX_SHORT_LEN + 1))
            .is_err());

        let id = library.collections()[0].id;
        for i in 0..MAX_ITEMS_PER_COLLECTION {
            assert!(library.add_item(id, format!("{i}.mkv")).unwrap());
        }
        assert!(library.add_item(id, "overflow.mkv").is_err());
        assert!(library.add_item(id, "").is_err());

        let mut rule = SmartRule {
            genres: vec!["g".into(); MAX_RULE_TERMS + 1],
            ..Default::default()
        };
        assert!(rule.validate().is_err());
        rule.genres.clear();
        rule.title_tokens = vec!["x".repeat(MAX_SHORT_LEN + 1)];
        assert!(rule.validate().is_err());
        rule.title_tokens.clear();
        rule.title_tokens = vec![" trailing ".into()];
        assert!(rule.validate().is_err());
    }
}

//! UI-free adapter between the path-based collection model and the library DB.
//!
//! [`crate::library_collections`] owns ordered manual paths and smart rules;
//! [`crate::library_db`] stores collections keyed by library item ids. This
//! module is the mapping between them: it loads rows into a [`CollectionLibrary`],
//! keeps a copy in memory, and writes every change back through one SQLite
//! transaction. Smart playlist definitions are stored as versioned JSON in the
//! `smart_playlists` table and evaluated with [`crate::smart_playlists`] against
//! caller-supplied items; results are cached by playlist id and item fingerprint.
//!
//! The DB has no smart-rule column, so collection rules live only in memory
//! until a schema adds one; smart playlists are the persistent rule format.
//! Nothing here reads the disk, starts playback or touches GPUI.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::error::Error as StdError;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::{params, OptionalExtension, Transaction};

use crate::library::MediaKind;
use crate::library_collections::{
    CollectionLibrary, SmartRule, MAX_ITEMS_PER_COLLECTION, MAX_NAME_LEN,
};
use crate::library_db::LibraryDb;
use crate::player::path_key;
use crate::smart_playlists::{self, SmartItem, SmartPlaylist};

const MAX_PATH_BYTES: usize = 1024;
/// One extra byte lets readers reject an oversized stored path rather than
/// silently truncating it into a valid one.
const BOUNDED_PATH: &str = "substr(path, 1, 1025)";
const MAX_CACHE_ENTRIES: usize = 64;
const MAX_EVAL_ITEMS: usize = 100_000;

#[derive(Debug)]
pub enum Error {
    /// The pure model rejected an operation before any DB write.
    Model(String),
    /// Storage changed underneath the adapter, or a name is already taken.
    Conflict(String),
    Store(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Model(message) => write!(f, "invalid collection change: {message}"),
            Self::Conflict(message) => write!(f, "collection conflict: {message}"),
            Self::Store(message) => write!(f, "collection storage failed: {message}"),
        }
    }
}

impl StdError for Error {}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Store(error.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Non-fatal differences found while loading or saving. Missing paths stay in
/// the in-memory model but cannot be written as DB memberships.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConflictReport {
    pub missing_paths: Vec<PathBuf>,
    /// Path text in the DB differed from the model but identified the same item.
    pub path_changes: Vec<(PathBuf, PathBuf)>,
    pub renamed_collections: Vec<String>,
}

impl ConflictReport {
    pub fn is_empty(&self) -> bool {
        self.missing_paths.is_empty()
            && self.path_changes.is_empty()
            && self.renamed_collections.is_empty()
    }
}

/// Holds the in-memory model plus the id/membership state needed to detect
/// writes made outside the adapter. All mutations validate on a clone first, so
/// a failed transaction leaves both memory and DB untouched.
pub struct CollectionDbAdapter {
    db: Arc<Mutex<LibraryDb>>,
    library: CollectionLibrary,
    /// Model id to DB id; IDs are stable across saves of an existing collection.
    db_ids: HashMap<u64, i64>,
    /// Membership last seen in the DB, used to detect concurrent writes.
    membership: HashMap<u64, Vec<i64>>,
    cache: HashMap<(i64, u64), Vec<SmartItem>>,
}

impl CollectionDbAdapter {
    pub fn new(db: Arc<Mutex<LibraryDb>>) -> Self {
        Self {
            db,
            library: CollectionLibrary::new(),
            db_ids: HashMap::new(),
            membership: HashMap::new(),
            cache: HashMap::new(),
        }
    }

    pub fn library(&self) -> &CollectionLibrary {
        &self.library
    }

    /// DB id of a collection, for hosts that need to reference the row.
    pub fn collection_db_id(&self, id: u64) -> Option<i64> {
        self.db_ids.get(&id).copied()
    }

    fn lock(&self) -> MutexGuard<'_, LibraryDb> {
        self.db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Rebuild the model from the DB. Unreadable paths and duplicate names are
    /// reported instead of aborting the load.
    pub fn load(&mut self) -> Result<ConflictReport> {
        let db = self.lock();
        let tx = db.connection().unchecked_transaction()?;
        let items = load_items(&tx)?;
        let by_id: HashMap<i64, (PathBuf, bool)> = items
            .iter()
            .map(|(id, path, missing)| (*id, (path.clone(), *missing)))
            .collect();
        let rows = load_collection_rows(&tx)?;

        let mut library = CollectionLibrary::new();
        let mut db_ids = HashMap::new();
        let mut membership = HashMap::new();
        let mut report = ConflictReport::default();

        for row in rows {
            let name = if library.find_by_name(&row.name).is_some() {
                let unique = unique_name(&row.name, &library);
                report.renamed_collections.push(unique.clone());
                unique
            } else {
                row.name
            };
            let id = library
                .create(&name, &row.description, &row.color, "")
                .map_err(Error::Model)?;
            db_ids.insert(id, row.id);

            let members = membership_ids(&tx, row.id)?;
            let mut paths: Vec<PathBuf> = Vec::new();
            for &item_id in &members {
                let Some((path, missing)) = by_id.get(&item_id) else {
                    report
                        .missing_paths
                        .push(PathBuf::from(format!("item:{item_id}")));
                    continue;
                };
                if *missing {
                    report.missing_paths.push(path.to_path_buf());
                }
                if !paths.iter().any(|known| path_key(known) == path_key(path)) {
                    paths.push(path.to_path_buf());
                }
            }
            for path in paths {
                library.add_item(id, path).map_err(Error::Model)?;
            }
            membership.insert(id, members);
        }

        tx.commit()?;
        drop(db);
        self.library = library;
        self.db_ids = db_ids;
        self.membership = membership;
        self.cache.clear();
        Ok(report)
    }

    /// Re-persist the current model, e.g. after paths changed on disk.
    pub fn save(&mut self) -> Result<ConflictReport> {
        let mut candidate = self.library.clone();
        let mut ids = self.db_ids.clone();
        let mut membership = self.membership.clone();
        let report = self.persist(&mut candidate, &mut ids, &mut membership)?;
        self.library = candidate;
        self.db_ids = ids;
        self.membership = membership;
        Ok(report)
    }

    fn mutate<T>(
        &mut self,
        change: impl FnOnce(&mut CollectionLibrary) -> std::result::Result<T, String>,
    ) -> Result<(T, ConflictReport)> {
        let mut candidate = self.library.clone();
        let value = change(&mut candidate).map_err(Error::Model)?;
        let mut ids = self.db_ids.clone();
        let mut membership = self.membership.clone();
        let report = self.persist(&mut candidate, &mut ids, &mut membership)?;
        self.library = candidate;
        self.db_ids = ids;
        self.membership = membership;
        Ok((value, report))
    }

    pub fn create_collection(
        &mut self,
        name: &str,
        description: &str,
        color: &str,
        tag: &str,
    ) -> Result<(u64, ConflictReport)> {
        self.mutate(|library| library.create(name, description, color, tag))
    }

    pub fn rename_collection(&mut self, id: u64, name: &str) -> Result<ConflictReport> {
        self.mutate(|library| library.rename(id, name))
            .map(|(_, report)| report)
    }

    pub fn set_collection_details(
        &mut self,
        id: u64,
        description: &str,
        color: &str,
        tag: &str,
    ) -> Result<ConflictReport> {
        self.mutate(|library| library.set_details(id, description, color, tag))
            .map(|(_, report)| report)
    }

    pub fn set_smart_rule(&mut self, id: u64, rule: Option<SmartRule>) -> Result<ConflictReport> {
        self.mutate(|library| library.set_smart_rule(id, rule))
            .map(|(_, report)| report)
    }

    pub fn delete_collection(&mut self, id: u64) -> Result<(bool, ConflictReport)> {
        self.mutate(|library| Ok(library.delete(id).is_some()))
    }

    pub fn duplicate_collection(&mut self, id: u64) -> Result<(u64, ConflictReport)> {
        self.mutate(|library| library.duplicate(id))
    }

    pub fn add_collection_item(
        &mut self,
        id: u64,
        path: impl Into<PathBuf>,
    ) -> Result<(bool, ConflictReport)> {
        self.mutate(|library| library.add_item(id, path))
    }

    pub fn remove_collection_item(
        &mut self,
        id: u64,
        path: &Path,
    ) -> Result<(bool, ConflictReport)> {
        let path = path.to_path_buf();
        self.mutate(|library| Ok(library.remove_item(id, &path)))
    }

    pub fn reorder_collection_item(
        &mut self,
        id: u64,
        from: usize,
        to: usize,
    ) -> Result<ConflictReport> {
        self.mutate(|library| library.reorder_item(id, from, to))
            .map(|(_, report)| report)
    }

    /// Reconcile a whole model into the DB in one transaction. `candidate`,
    /// `ids` and `membership` are only adopted by the caller after commit.
    fn persist(
        &self,
        candidate: &mut CollectionLibrary,
        ids: &mut HashMap<u64, i64>,
        membership: &mut HashMap<u64, Vec<i64>>,
    ) -> Result<ConflictReport> {
        let db = self.lock();
        let tx = db.connection().unchecked_transaction()?;
        let items = load_items(&tx)?;
        let by_key: HashMap<String, (i64, PathBuf, bool)> = items
            .iter()
            .map(|(id, path, missing)| (path_key(path), (*id, path.clone(), *missing)))
            .collect();
        let rows = load_collection_rows(&tx)?;
        let db_names: HashMap<String, i64> = rows
            .iter()
            .map(|row| (row.name.to_lowercase(), row.id))
            .collect();
        let mut report = ConflictReport::default();

        // The DB is the source of truth for path text; a moved/renamed file
        // with the same identity updates the model instead of losing membership.
        for collection in &mut candidate.collections {
            for path in &mut collection.items {
                if let Some((_, db_path, missing)) = by_key.get(&path_key(path)).cloned() {
                    if missing {
                        report.missing_paths.push(path.clone());
                    }
                    if *path != db_path {
                        report.path_changes.push((path.clone(), db_path.clone()));
                        *path = db_path;
                    }
                } else {
                    report.missing_paths.push(path.clone());
                }
            }
        }

        for collection in &candidate.collections {
            let key = collection.name.to_lowercase();
            if let Some(existing) = db_names.get(&key) {
                if ids.get(&collection.id) != Some(existing) {
                    return Err(Error::Conflict(format!(
                        "collection name already exists in the database: {}",
                        collection.name
                    )));
                }
            }
        }

        for (model_id, db_id) in ids.iter() {
            let Some(_) = candidate.get(*model_id) else {
                continue;
            };
            if !rows.iter().any(|row| row.id == *db_id) {
                return Err(Error::Conflict(format!(
                    "collection row {db_id} changed outside the adapter"
                )));
            }
            let current = membership_ids(&tx, *db_id)?;
            if membership.get(model_id).map(Vec::as_slice) != Some(current.as_slice()) {
                return Err(Error::Conflict(format!(
                    "membership of collection {db_id} changed outside the adapter"
                )));
            }
        }

        let removed: Vec<i64> = ids
            .iter()
            .filter(|(model_id, _)| candidate.get(**model_id).is_none())
            .map(|(_, db_id)| *db_id)
            .collect();
        for db_id in removed {
            tx.execute("DELETE FROM collections WHERE id = ?1", params![db_id])?;
        }
        ids.retain(|model_id, _| candidate.get(*model_id).is_some());
        membership.retain(|model_id, _| candidate.get(*model_id).is_some());

        for (position, collection) in candidate.collections.iter().enumerate() {
            let order =
                i64::try_from(position).map_err(|_| Error::Model("too many collections".into()))?;
            let db_id = if let Some(id) = ids.get(&collection.id).copied() {
                id
            } else {
                tx.execute(
                    "INSERT INTO collections (name, description, color, sort_order)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![
                        collection.name,
                        collection.description,
                        collection.color,
                        order
                    ],
                )?;
                let id = tx.last_insert_rowid();
                ids.insert(collection.id, id);
                membership.insert(collection.id, Vec::new());
                id
            };
            tx.execute(
                "UPDATE collections SET name = ?2, description = ?3, color = ?4,
                     sort_order = ?5 WHERE id = ?1",
                params![
                    db_id,
                    collection.name,
                    collection.description,
                    collection.color,
                    order
                ],
            )?;

            let mut desired = Vec::new();
            let mut wanted = HashSet::new();
            for path in &collection.items {
                if let Some((item_id, _, _)) = by_key.get(&path_key(path)) {
                    if wanted.insert(*item_id) {
                        desired.push(*item_id);
                    }
                }
            }
            let current = membership_ids(&tx, db_id)?;
            for item_id in &current {
                if !wanted.contains(item_id) {
                    tx.execute(
                        "DELETE FROM collection_items WHERE collection_id = ?1 AND item_id = ?2",
                        params![db_id, item_id],
                    )?;
                }
            }
            for (position, item_id) in desired.iter().enumerate() {
                let position = i64::try_from(position)
                    .map_err(|_| Error::Model("too many collection items".into()))?;
                let changed = tx.execute(
                    "UPDATE collection_items SET position = ?3
                     WHERE collection_id = ?1 AND item_id = ?2",
                    params![db_id, item_id, position],
                )?;
                if changed == 0 {
                    tx.execute(
                        "INSERT INTO collection_items (collection_id, item_id, position)
                         VALUES (?1, ?2, ?3)",
                        params![db_id, item_id, position],
                    )?;
                }
            }
            membership.insert(collection.id, desired);
        }

        tx.commit()?;
        Ok(report)
    }

    /// Upsert a definition by name. Returns its DB id and whether it was new.
    pub fn save_smart_playlist(
        &mut self,
        playlist: &SmartPlaylist,
        sort_order: i64,
    ) -> Result<(i64, bool)> {
        let definition = smart_playlists::export_json(playlist).map_err(Error::Model)?;
        let db = self.lock();
        let tx = db.connection().unchecked_transaction()?;
        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM smart_playlists WHERE name = ?1 COLLATE NOCASE",
                params![playlist.name],
                |row| row.get(0),
            )
            .optional()?;
        let (id, created) = if let Some(id) = existing {
            tx.execute(
                "UPDATE smart_playlists SET definition = ?2, sort_order = ?3 WHERE id = ?1",
                params![id, definition, sort_order],
            )?;
            (id, false)
        } else {
            tx.execute(
                "INSERT INTO smart_playlists (name, definition, sort_order)
                 VALUES (?1, ?2, ?3)",
                params![playlist.name, definition, sort_order],
            )?;
            (tx.last_insert_rowid(), true)
        };
        tx.commit()?;
        drop(db);
        self.cache.retain(|(cached, _), _| *cached != id);
        Ok((id, created))
    }

    /// Load validated definitions with their DB ids.
    pub fn smart_playlists(&self) -> Result<Vec<(i64, SmartPlaylist)>> {
        let db = self.lock();
        let sql = "SELECT id, substr(name, 1, 257), substr(definition, 1, 65537), sort_order \
                   FROM smart_playlists ORDER BY sort_order, name, id";
        let mut statement = db.connection().prepare(sql)?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, name, definition, _) = row?;
            if name.is_empty() || name.len() > smart_playlists::MAX_NAME_BYTES {
                return Err(Error::Store(format!(
                    "invalid smart playlist name for row {id}"
                )));
            }
            let mut playlist = smart_playlists::import_json(&definition)
                .map_err(|error| Error::Store(format!("invalid playlist {id}: {error}")))?;
            if name_key(&playlist.name) != name_key(&name) {
                return Err(Error::Store(format!(
                    "playlist {id} definition name does not match its row"
                )));
            }
            playlist.name = name;
            out.push((id, playlist));
        }
        Ok(out)
    }

    pub fn delete_smart_playlist(&mut self, id: i64) -> Result<bool> {
        let db = self.lock();
        let changed = db
            .delete_smart_playlist(id)
            .map_err(|error| Error::Store(error.to_string()))?;
        if changed {
            drop(db);
            self.cache.retain(|(cached, _), _| *cached != id);
        }
        Ok(changed)
    }

    /// Evaluate a stored definition against supplied items. Repeated calls with
    /// the same items reuse the cached result; a save/delete invalidates it.
    pub fn evaluate_smart_playlist(
        &mut self,
        id: i64,
        items: &[SmartItem],
    ) -> Result<Vec<SmartItem>> {
        if items.len() > MAX_EVAL_ITEMS {
            return Err(Error::Model(format!(
                "playlist evaluation is limited to {MAX_EVAL_ITEMS} items"
            )));
        }
        let playlists = self.smart_playlists()?;
        let playlist = playlists
            .iter()
            .find(|(playlist_id, _)| *playlist_id == id)
            .map(|(_, playlist)| playlist)
            .ok_or_else(|| Error::Model(format!("unknown smart playlist: {id}")))?;
        let fingerprint = fingerprint(items);
        if let Some(cached) = self.cache.get(&(id, fingerprint)) {
            return Ok(cached.clone());
        }
        let result = smart_playlists::evaluate(items, playlist).map_err(Error::Model)?;
        if self.cache.len() >= MAX_CACHE_ENTRIES {
            self.cache.clear();
        }
        self.cache.insert((id, fingerprint), result.clone());
        Ok(result)
    }

    pub fn cache_len(&self) -> usize {
        self.cache.len()
    }
}

fn name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn unique_name(preferred: &str, library: &CollectionLibrary) -> String {
    if library.find_by_name(preferred).is_none() {
        return preferred.to_owned();
    }
    for number in 2..=u32::MAX {
        let suffix = format!(" ({number})");
        let keep = MAX_NAME_LEN.saturating_sub(suffix.chars().count());
        let base: String = preferred.chars().take(keep).collect();
        let candidate = format!("{base}{suffix}");
        if library.find_by_name(&candidate).is_none() {
            return candidate;
        }
    }
    preferred.to_owned()
}

fn load_items(tx: &Transaction<'_>) -> Result<Vec<(i64, PathBuf, bool)>> {
    let sql = format!("SELECT id, {BOUNDED_PATH}, missing FROM items ORDER BY id");
    let mut statement = tx.prepare(&sql)?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)? != 0,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, path, missing) = row?;
        if path.is_empty() || path.len() > MAX_PATH_BYTES {
            return Err(Error::Store(format!("invalid path for item {id}")));
        }
        out.push((id, PathBuf::from(path), missing));
    }
    Ok(out)
}

struct DbCollection {
    id: i64,
    name: String,
    description: String,
    color: String,
}

fn load_collection_rows(tx: &Transaction<'_>) -> Result<Vec<DbCollection>> {
    let sql = "SELECT id, substr(name, 1, 121), substr(description, 1, 2001), \
               substr(color, 1, 33) FROM collections ORDER BY sort_order, name, id";
    let mut statement = tx.prepare(sql)?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, name, description, color) = row?;
        if name.trim().is_empty()
            || name.len() > crate::library_collections::MAX_NAME_LEN
            || description.len() > crate::library_collections::MAX_DETAIL_LEN
            || color.len() > crate::library_collections::MAX_SHORT_LEN
        {
            return Err(Error::Store(format!("invalid collection row {id}")));
        }
        out.push(DbCollection {
            id,
            name,
            description,
            color,
        });
    }
    Ok(out)
}

fn membership_ids(tx: &Transaction<'_>, collection_id: i64) -> Result<Vec<i64>> {
    let mut statement = tx.prepare(
        "SELECT item_id FROM collection_items WHERE collection_id = ?1 \
         ORDER BY position, item_id",
    )?;
    let rows = statement.query_map(params![collection_id], |row| row.get::<_, i64>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    if out.len() > MAX_ITEMS_PER_COLLECTION {
        return Err(Error::Store(format!(
            "collection {collection_id} has too many members"
        )));
    }
    Ok(out)
}

fn fingerprint(items: &[SmartItem]) -> u64 {
    let mut hasher = DefaultHasher::new();
    (items.len() as u64).hash(&mut hasher);
    for item in items {
        path_key(&item.path).hash(&mut hasher);
        let kind = match item.kind {
            MediaKind::Movie => 0u8,
            MediaKind::Episode => 1,
            MediaKind::Other => 2,
        };
        kind.hash(&mut hasher);
        item.title.hash(&mut hasher);
        item.year.hash(&mut hasher);
        item.genres.hash(&mut hasher);
        item.runtime_secs.hash(&mut hasher);
        item.rating.map(f64::to_bits).hash(&mut hasher);
        item.watched.hash(&mut hasher);
        item.last_played.hash(&mut hasher);
        item.date_added.hash(&mut hasher);
    }
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{LibraryItem, LocalMetadata};
    use crate::library_db::{ItemInput, SourceInput};
    use crate::smart_playlists::{Field, Operator, Rule};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDb {
        path: PathBuf,
        dir: PathBuf,
    }

    impl TempDb {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "nova-collection-adapter-test-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self {
                path: dir.join("library.sqlite3"),
                dir,
            }
        }

        fn db(&self) -> Arc<Mutex<LibraryDb>> {
            Arc::new(Mutex::new(LibraryDb::open(&self.path).unwrap()))
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn source(db: &LibraryDb) -> i64 {
        db.upsert_source(SourceInput {
            path: "C:/lib".into(),
            name: None,
            enabled: true,
        })
        .unwrap()
        .id
    }

    fn add_item(db: &LibraryDb, source_id: i64, name: &str) -> i64 {
        db.upsert_item(ItemInput {
            source_id,
            path: format!("C:/lib/{name}"),
            kind: "movie".into(),
            title: Some(name.trim_end_matches(".mkv").into()),
        })
        .unwrap()
        .id
    }

    fn paths(library: &CollectionLibrary, id: u64) -> Vec<String> {
        library
            .get(id)
            .unwrap()
            .items
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect()
    }

    fn smart_item(name: &str, title: &str) -> SmartItem {
        let item = LibraryItem {
            path: PathBuf::from(format!("C:/lib/{name}")),
            kind: MediaKind::Movie,
            metadata: LocalMetadata {
                title: Some(title.into()),
                ..Default::default()
            },
            metadata_issue: None,
            sidecars: Default::default(),
        };
        SmartItem::from_library(&item, crate::smart_playlists::WatchMetadata::default())
    }

    #[test]
    fn collections_roundtrip_with_order_and_stable_ids() {
        let temp = TempDb::new("roundtrip");
        let db = temp.db();
        {
            let db = db.lock().unwrap();
            let source_id = source(&db);
            for name in ["a.mkv", "b.mkv", "c.mkv"] {
                add_item(&db, source_id, name);
            }
        };

        let mut adapter = CollectionDbAdapter::new(db.clone());
        adapter.load().unwrap();
        let (id, _) = adapter
            .create_collection("Favorites", "desc", "#fff", "tag")
            .unwrap();
        for name in ["a.mkv", "b.mkv", "c.mkv"] {
            assert!(
                adapter
                    .add_collection_item(id, format!("C:/lib/{name}"))
                    .unwrap()
                    .0
            );
        }
        adapter.reorder_collection_item(id, 0, 2).unwrap();
        assert_eq!(
            paths(adapter.library(), id),
            vec!["C:/lib/b.mkv", "C:/lib/c.mkv", "C:/lib/a.mkv"]
        );
        let db_id = adapter.collection_db_id(id).unwrap();

        let mut reloaded = CollectionDbAdapter::new(db.clone());
        reloaded.load().unwrap();
        let reloaded_id = reloaded.library().collections()[0].id;
        assert_eq!(reloaded.collection_db_id(reloaded_id), Some(db_id));
        assert_eq!(
            paths(reloaded.library(), reloaded_id),
            vec!["C:/lib/b.mkv", "C:/lib/c.mkv", "C:/lib/a.mkv"]
        );
        let stored = db
            .lock()
            .unwrap()
            .collection_with_items(db_id)
            .unwrap()
            .unwrap();
        assert_eq!(stored.collection.name, "Favorites");
        assert_eq!(stored.item_ids.len(), 3);
    }

    #[test]
    fn smart_playlist_save_load_evaluate_and_cache() {
        let temp = TempDb::new("playlist");
        let db = temp.db();
        let mut playlist = SmartPlaylist::new("Arrivals");
        playlist
            .rules
            .push(Rule::new(Field::Title, Operator::Contains, "arrival"));

        let mut adapter = CollectionDbAdapter::new(db);
        let (id, created) = adapter.save_smart_playlist(&playlist, 0).unwrap();
        assert!(created);
        let loaded = adapter.smart_playlists().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].0, id);
        assert_eq!(loaded[0].1, playlist);

        let items = vec![
            smart_item("arrival.mkv", "Arrival"),
            smart_item("other.mkv", "Other"),
        ];
        let result = adapter.evaluate_smart_playlist(id, &items).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].path, PathBuf::from("C:/lib/arrival.mkv"));
        assert_eq!(adapter.cache_len(), 1);
        assert_eq!(adapter.evaluate_smart_playlist(id, &items).unwrap(), result);

        playlist.rules.clear();
        adapter.save_smart_playlist(&playlist, 1).unwrap();
        assert_eq!(adapter.cache_len(), 0);
        assert_eq!(
            adapter.evaluate_smart_playlist(id, &items).unwrap().len(),
            2
        );
    }

    #[test]
    fn missing_items_are_reported_without_losing_membership() {
        let temp = TempDb::new("missing");
        let db = temp.db();
        let present = {
            let db = db.lock().unwrap();
            let source_id = source(&db);
            add_item(&db, source_id, "present.mkv")
        };

        let mut adapter = CollectionDbAdapter::new(db.clone());
        adapter.load().unwrap();
        let (id, _) = adapter.create_collection("Favorites", "", "", "").unwrap();
        assert!(
            adapter
                .add_collection_item(id, "C:/lib/present.mkv")
                .unwrap()
                .0
        );
        let (_, report) = adapter
            .add_collection_item(id, "C:/lib/missing.mkv")
            .unwrap();
        assert_eq!(
            report.missing_paths,
            vec![PathBuf::from("C:/lib/missing.mkv")]
        );
        assert_eq!(adapter.library().get(id).unwrap().items.len(), 2);
        let db_id = adapter.collection_db_id(id).unwrap();
        assert_eq!(
            db.lock()
                .unwrap()
                .collection_with_items(db_id)
                .unwrap()
                .unwrap()
                .item_ids,
            vec![present]
        );

        db.lock().unwrap().set_item_missing(present, true).unwrap();
        let mut reloaded = CollectionDbAdapter::new(db.clone());
        let report = reloaded.load().unwrap();
        assert!(report
            .missing_paths
            .contains(&PathBuf::from("C:/lib/present.mkv")));
        assert_eq!(reloaded.library().collections()[0].items.len(), 1);
    }

    #[test]
    fn duplicate_names_are_rejected_before_any_write() {
        let temp = TempDb::new("duplicate");
        let db = temp.db();
        {
            let db = db.lock().unwrap();
            let source_id = source(&db);
            add_item(&db, source_id, "a.mkv");
        }
        let mut adapter = CollectionDbAdapter::new(db.clone());
        adapter.load().unwrap();
        let (id, _) = adapter.create_collection("Favorites", "", "", "").unwrap();
        let (other, _) = adapter.create_collection("Other", "", "", "").unwrap();

        assert!(matches!(
            adapter.create_collection("favorites", "", "", ""),
            Err(Error::Model(_))
        ));
        assert!(matches!(
            adapter.rename_collection(other, "FAVORITES"),
            Err(Error::Model(_))
        ));
        assert_eq!(adapter.library().get(id).unwrap().name, "Favorites");
        assert_eq!(adapter.library().collections().len(), 2);
        assert_eq!(db.lock().unwrap().collections().unwrap().len(), 2);
    }

    #[test]
    fn external_membership_change_aborts_reorder_without_partial_writes() {
        let temp = TempDb::new("reorder-failure");
        let db = temp.db();
        let ids = {
            let db = db.lock().unwrap();
            let source_id = source(&db);
            (
                add_item(&db, source_id, "a.mkv"),
                add_item(&db, source_id, "b.mkv"),
                add_item(&db, source_id, "c.mkv"),
            )
        };

        let mut adapter = CollectionDbAdapter::new(db.clone());
        adapter.load().unwrap();
        let (id, _) = adapter.create_collection("Favorites", "", "", "").unwrap();
        for name in ["a.mkv", "b.mkv", "c.mkv"] {
            adapter
                .add_collection_item(id, format!("C:/lib/{name}"))
                .unwrap();
        }
        let db_id = adapter.collection_db_id(id).unwrap();
        {
            let db = db.lock().unwrap();
            db.connection()
                .execute(
                    "DELETE FROM collection_items WHERE collection_id = ?1 AND item_id = ?2",
                    params![db_id, ids.1],
                )
                .unwrap();
        }

        assert!(matches!(
            adapter.reorder_collection_item(id, 0, 1),
            Err(Error::Conflict(_))
        ));
        assert_eq!(
            paths(adapter.library(), id),
            vec!["C:/lib/a.mkv", "C:/lib/b.mkv", "C:/lib/c.mkv"]
        );
        let stored = db
            .lock()
            .unwrap()
            .collection_with_items(db_id)
            .unwrap()
            .unwrap();
        assert_eq!(stored.item_ids, vec![ids.0, ids.2]);
    }
}

//! UI-free smart-playlist service: durable CRUD, cached evaluation and queue
//! resolution over caller-supplied library items.
//!
//! The service owns no database, filesystem, clock or GPUI state. Definitions
//! are stored as versioned JSON through [`PlaylistStore`]; items and watch
//! metadata arrive in an [`ItemSnapshot`]. Results are cached under the
//! playlist's definition revision and the snapshot revision, so a library
//! change (a new snapshot revision) or a definition edit forces a recompute.
//! A snapshot older than the last one accepted for a playlist is rejected
//! instead of quietly serving or caching out-of-date results.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::fmt;

use crate::library::{LibraryItem, MediaKind};
use crate::playback_session::QueueItem;
use crate::smart_playlists::{self, Preview, SmartItem, SmartPlaylist, WatchMetadata};

/// Stable identifier of a stored definition.
pub type PlaylistId = i64;
/// Monotonic version of a definition or of an item snapshot.
pub type Revision = u64;

/// One stored definition. `revision` changes on every edit; a store adapter
/// must bump it so cached evaluations cannot survive a definition change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistRecord {
    pub id: PlaylistId,
    pub name: String,
    /// Versioned JSON written by [`smart_playlists::export_json`].
    pub definition: String,
    pub sort_order: i64,
    pub revision: Revision,
}

/// Persistence boundary for definitions. Implementations own their ids and
/// assign revision `1` on insert, incrementing it on every update. Names are
/// unique case-insensitively; the service checks that before writing, and a
/// database adapter should also enforce it with a `NOCASE` unique index.
pub trait PlaylistStore {
    fn insert(
        &self,
        name: &str,
        definition: &str,
        sort_order: i64,
    ) -> Result<PlaylistRecord, String>;
    /// `None` means the id does not exist.
    fn update(
        &self,
        id: PlaylistId,
        name: &str,
        definition: &str,
        sort_order: i64,
    ) -> Result<Option<PlaylistRecord>, String>;
    fn get(&self, id: PlaylistId) -> Result<Option<PlaylistRecord>, String>;
    fn all(&self) -> Result<Vec<PlaylistRecord>, String>;
    fn remove(&self, id: PlaylistId) -> Result<bool, String>;
}

/// Single-process store used by callers without a database and by tests.
#[derive(Debug, Default)]
pub struct MemoryStore {
    next_id: Cell<PlaylistId>,
    records: RefCell<BTreeMap<PlaylistId, PlaylistRecord>>,
}

impl PlaylistStore for MemoryStore {
    fn insert(
        &self,
        name: &str,
        definition: &str,
        sort_order: i64,
    ) -> Result<PlaylistRecord, String> {
        let id = self.next_id.get() + 1;
        let record = PlaylistRecord {
            id,
            name: name.to_owned(),
            definition: definition.to_owned(),
            sort_order,
            revision: 1,
        };
        self.next_id.set(id);
        self.records.borrow_mut().insert(id, record.clone());
        Ok(record)
    }

    fn update(
        &self,
        id: PlaylistId,
        name: &str,
        definition: &str,
        sort_order: i64,
    ) -> Result<Option<PlaylistRecord>, String> {
        let mut records = self.records.borrow_mut();
        let Some(record) = records.get_mut(&id) else {
            return Ok(None);
        };
        record.name = name.to_owned();
        record.definition = definition.to_owned();
        record.sort_order = sort_order;
        record.revision += 1;
        Ok(Some(record.clone()))
    }

    fn get(&self, id: PlaylistId) -> Result<Option<PlaylistRecord>, String> {
        Ok(self.records.borrow().get(&id).cloned())
    }

    fn all(&self) -> Result<Vec<PlaylistRecord>, String> {
        Ok(self.records.borrow().values().cloned().collect())
    }

    fn remove(&self, id: PlaylistId) -> Result<bool, String> {
        Ok(self.records.borrow_mut().remove(&id).is_some())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Invalid(String),
    DuplicateName(String),
    NotFound(PlaylistId),
    StaleSnapshot {
        id: PlaylistId,
        expected: Revision,
        got: Revision,
    },
    Store(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => write!(f, "invalid smart playlist: {message}"),
            Self::DuplicateName(name) => write!(f, "smart playlist name '{name}' already exists"),
            Self::NotFound(id) => write!(f, "smart playlist {id} does not exist"),
            Self::StaleSnapshot { id, expected, got } => write!(
                f,
                "snapshot revision {got} is stale for smart playlist {id} (last seen {expected})"
            ),
            Self::Store(message) => write!(f, "smart playlist store: {message}"),
        }
    }
}

impl std::error::Error for Error {}

/// Library items and their watch metadata, versioned by the caller. Bump
/// `revision` whenever the supplied items or watch fields change.
#[derive(Debug, Clone)]
pub struct ItemSnapshot {
    pub revision: Revision,
    pub items: Vec<SmartItem>,
}

impl ItemSnapshot {
    pub fn new(revision: Revision, items: Vec<SmartItem>) -> Self {
        Self { revision, items }
    }
}

/// Build a snapshot from library items and the watch state supplied for each.
pub fn item_snapshot(
    revision: Revision,
    entries: Vec<(LibraryItem, WatchMetadata)>,
) -> ItemSnapshot {
    ItemSnapshot::new(
        revision,
        entries
            .iter()
            .map(|(item, watch)| SmartItem::from_library(item, *watch))
            .collect(),
    )
}

/// Kind attached to a resolved queue entry. Database rows spell shows
/// `series`; queue and UI language calls them `show`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Movie,
    Show,
    Season,
    Episode,
    Other,
}

impl EntryKind {
    /// Map a stored library kind (`items.kind` / provider kind) to a queue kind.
    pub fn from_library_kind(kind: &str) -> Option<Self> {
        match kind.trim().to_ascii_lowercase().as_str() {
            "movie" => Some(Self::Movie),
            "series" | "show" => Some(Self::Show),
            "season" => Some(Self::Season),
            "episode" => Some(Self::Episode),
            "other" => Some(Self::Other),
            _ => None,
        }
    }

    pub fn from_media_kind(kind: MediaKind) -> Self {
        match kind {
            MediaKind::Movie => Self::Movie,
            MediaKind::Episode => Self::Episode,
            MediaKind::Other => Self::Other,
        }
    }
}

/// A playlist result path resolved into something the player can queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueEntry {
    pub item: QueueItem,
    pub kind: EntryKind,
}

impl QueueEntry {
    pub fn from_smart(item: &SmartItem) -> Self {
        Self {
            item: QueueItem::from_location(item.path.to_string_lossy().into_owned()),
            kind: EntryKind::from_media_kind(item.kind),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheStats {
    pub hits: usize,
    pub misses: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    id: PlaylistId,
    definition_revision: Revision,
    snapshot_revision: Revision,
}

#[derive(Debug, Clone)]
struct Cached {
    items: Vec<SmartItem>,
    preview: Preview,
}

/// Validates the record name and the versioned definition together, reusing
/// the pure model's bounds so the two never drift apart.
fn validate_named(name: &str, definition: &str) -> Result<SmartPlaylist, Error> {
    let playlist = smart_playlists::import_json(definition).map_err(Error::Invalid)?;
    let mut renamed = playlist.clone();
    renamed.name = name.to_owned();
    smart_playlists::validate(&renamed).map_err(Error::Invalid)?;
    Ok(playlist)
}

/// UI-free service over any definition store. All evaluation is driven by the
/// snapshot passed to each call; nothing here reads live library state.
#[derive(Debug)]
pub struct SmartPlaylistService<S = MemoryStore> {
    store: S,
    cache: RefCell<HashMap<CacheKey, Cached>>,
    last_snapshot: RefCell<HashMap<PlaylistId, Revision>>,
    hits: Cell<usize>,
    misses: Cell<usize>,
}

impl Default for SmartPlaylistService<MemoryStore> {
    fn default() -> Self {
        Self::new(MemoryStore::default())
    }
}

impl<S: PlaylistStore> SmartPlaylistService<S> {
    pub fn new(store: S) -> Self {
        Self {
            store,
            cache: RefCell::new(HashMap::new()),
            last_snapshot: RefCell::new(HashMap::new()),
            hits: Cell::new(0),
            misses: Cell::new(0),
        }
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    pub fn cache_stats(&self) -> CacheStats {
        CacheStats {
            hits: self.hits.get(),
            misses: self.misses.get(),
        }
    }

    pub fn create(
        &self,
        name: &str,
        definition: &str,
        sort_order: i64,
    ) -> Result<PlaylistRecord, Error> {
        validate_named(name, definition)?;
        self.ensure_unique(name, None)?;
        self.store
            .insert(name, definition, sort_order)
            .map_err(Error::Store)
    }

    pub fn update(
        &self,
        id: PlaylistId,
        name: &str,
        definition: &str,
        sort_order: i64,
    ) -> Result<PlaylistRecord, Error> {
        validate_named(name, definition)?;
        self.ensure_unique(name, Some(id))?;
        let updated = self
            .store
            .update(id, name, definition, sort_order)
            .map_err(Error::Store)?
            .ok_or(Error::NotFound(id))?;
        self.invalidate(id);
        Ok(updated)
    }

    pub fn get(&self, id: PlaylistId) -> Result<Option<PlaylistRecord>, Error> {
        self.store.get(id).map_err(Error::Store)
    }

    pub fn list(&self) -> Result<Vec<PlaylistRecord>, Error> {
        self.store.all().map_err(Error::Store)
    }

    pub fn delete(&self, id: PlaylistId) -> Result<bool, Error> {
        let removed = self.store.remove(id).map_err(Error::Store)?;
        if removed {
            self.invalidate(id);
            self.last_snapshot.borrow_mut().remove(&id);
        }
        Ok(removed)
    }

    /// Evaluate the definition for `id` against one snapshot. A cache hit
    /// returns the same items without re-running the rules.
    pub fn evaluate(
        &self,
        id: PlaylistId,
        snapshot: &ItemSnapshot,
    ) -> Result<Vec<SmartItem>, Error> {
        Ok(self.compute(id, snapshot)?.items)
    }

    /// Matched / returned counts plus a per-rule breakdown.
    pub fn preview(&self, id: PlaylistId, snapshot: &ItemSnapshot) -> Result<Preview, Error> {
        Ok(self.compute(id, snapshot)?.preview)
    }

    /// Resolve cached result paths into queue entries, in playlist order.
    pub fn queue_entries(
        &self,
        id: PlaylistId,
        snapshot: &ItemSnapshot,
    ) -> Result<Vec<QueueEntry>, Error> {
        Ok(self
            .compute(id, snapshot)?
            .items
            .iter()
            .map(QueueEntry::from_smart)
            .collect())
    }

    fn ensure_unique(&self, name: &str, except: Option<PlaylistId>) -> Result<(), Error> {
        let duplicate = self
            .store
            .all()
            .map_err(Error::Store)?
            .into_iter()
            .any(|record| Some(record.id) != except && record.name.eq_ignore_ascii_case(name));
        if duplicate {
            Err(Error::DuplicateName(name.to_owned()))
        } else {
            Ok(())
        }
    }

    fn invalidate(&self, id: PlaylistId) {
        self.cache.borrow_mut().retain(|key, _| key.id != id);
    }

    /// Reject an out-of-order snapshot before it can affect the cache. Equal
    /// revisions are allowed so a definition edit can re-evaluate the same
    /// item set.
    fn accept_snapshot(&self, id: PlaylistId, revision: Revision) -> Result<(), Error> {
        let mut seen = self.last_snapshot.borrow_mut();
        match seen.get(&id) {
            Some(&last) if revision < last => Err(Error::StaleSnapshot {
                id,
                expected: last,
                got: revision,
            }),
            _ => {
                seen.insert(id, revision);
                Ok(())
            }
        }
    }

    fn compute(&self, id: PlaylistId, snapshot: &ItemSnapshot) -> Result<Cached, Error> {
        let record = self
            .store
            .get(id)
            .map_err(Error::Store)?
            .ok_or(Error::NotFound(id))?;
        self.accept_snapshot(id, snapshot.revision)?;
        let key = CacheKey {
            id,
            definition_revision: record.revision,
            snapshot_revision: snapshot.revision,
        };
        if let Some(hit) = self.cache.borrow().get(&key) {
            self.hits.set(self.hits.get() + 1);
            return Ok(hit.clone());
        }
        self.misses.set(self.misses.get() + 1);
        let playlist = smart_playlists::import_json(&record.definition).map_err(Error::Invalid)?;
        let cached = Cached {
            items: smart_playlists::evaluate(&snapshot.items, &playlist).map_err(Error::Invalid)?,
            preview: smart_playlists::preview(&snapshot.items, &playlist)
                .map_err(Error::Invalid)?,
        };
        self.cache.borrow_mut().insert(key, cached.clone());
        Ok(cached)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::LocalMetadata;
    use crate::smart_playlists::{Field, Operator, Rule};
    use std::path::PathBuf;

    fn definition(name: &str, rules: Vec<Rule>) -> String {
        smart_playlists::export_json(&SmartPlaylist {
            name: name.into(),
            rules,
            ..Default::default()
        })
        .unwrap()
    }

    fn movie(path: &str, title: &str) -> SmartItem {
        SmartItem {
            path: PathBuf::from(path),
            kind: MediaKind::Movie,
            title: Some(title.into()),
            year: None,
            genres: Vec::new(),
            runtime_secs: None,
            rating: None,
            watched: false,
            last_played: None,
            date_added: None,
        }
    }

    fn arrivals() -> ItemSnapshot {
        ItemSnapshot::new(
            1,
            vec![
                movie("C:/lib/Arrival.mkv", "Arrival"),
                movie("C:/lib/Other.mkv", "Other"),
            ],
        )
    }

    #[test]
    fn crud_validates_names_and_rules() {
        let service = SmartPlaylistService::default();
        let valid = definition("Inner", vec![]);
        assert!(matches!(
            service.create("  ", &valid, 0),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            service.create("Bad\u{1}", &valid, 0),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            service.create("X", "{not json", 0),
            Err(Error::Invalid(_))
        ));
        let bad_rule = definition("Inner", vec![Rule::new(Field::Title, Operator::Eq, "x")])
            .replace("\"operator\": \"eq\"", "\"operator\": \"gt\"");
        assert!(matches!(
            service.create("X", &bad_rule, 0),
            Err(Error::Invalid(_))
        ));

        let created = service.create("Arrivals", &valid, 1).unwrap();
        assert_eq!(created.revision, 1);
        assert!(matches!(
            service.update(created.id, "", &valid, 0),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            service.update(999, "X", &valid, 0),
            Err(Error::NotFound(_))
        ));
        let updated = service.update(created.id, "Arrivals", &valid, 3).unwrap();
        assert_eq!(updated.revision, 2);
        assert_eq!(updated.sort_order, 3);
        assert!(service.delete(created.id).unwrap());
        assert!(!service.delete(created.id).unwrap());
        assert!(service.get(created.id).unwrap().is_none());
        assert!(service.list().unwrap().is_empty());
    }

    #[test]
    fn duplicate_names_are_case_insensitive() {
        let service = SmartPlaylistService::default();
        let valid = definition("Inner", vec![]);
        let first = service.create("Sci-Fi", &valid, 0).unwrap();
        for name in ["sci-fi", "SCI-FI", "Sci-Fi"] {
            assert!(matches!(
                service.create(name, &valid, 0),
                Err(Error::DuplicateName(_))
            ));
        }
        assert_eq!(service.list().unwrap().len(), 1);
        assert!(service.update(first.id, "sci-fi", &valid, 0).is_ok());
        service.delete(first.id).unwrap();
        let recreated = service.create("sci-fi", &valid, 0).unwrap();
        assert_ne!(recreated.id, first.id);
    }

    #[test]
    fn evaluate_preview_and_queue_resolution_share_one_cache_entry() {
        let service = SmartPlaylistService::default();
        let valid = definition(
            "Inner",
            vec![Rule::new(Field::Title, Operator::Starts, "arr")],
        );
        let id = service.create("Recent", &valid, 0).unwrap().id;
        let snapshot = arrivals();

        let results = service.evaluate(id, &snapshot).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title.as_deref(), Some("Arrival"));
        let preview = service.preview(id, &snapshot).unwrap();
        assert_eq!(
            (preview.total, preview.matched, preview.returned),
            (2, 1, 1)
        );
        assert_eq!(preview.per_rule.len(), 1);
        assert_eq!(preview.per_rule[0].matched, 1);
        let entries = service.queue_entries(id, &snapshot).unwrap();
        assert_eq!(
            entries,
            vec![QueueEntry {
                item: QueueItem::from_location("C:/lib/Arrival.mkv"),
                kind: EntryKind::Movie,
            }]
        );
        assert_eq!(service.cache_stats(), CacheStats { hits: 2, misses: 1 });
    }

    #[test]
    fn cache_invalidates_on_definition_and_snapshot_revisions() {
        let service = SmartPlaylistService::default();
        let id = service
            .create(
                "Recent",
                &definition(
                    "Inner",
                    vec![Rule::new(Field::Title, Operator::Starts, "arr")],
                ),
                0,
            )
            .unwrap()
            .id;
        let snapshot = arrivals();

        service.evaluate(id, &snapshot).unwrap();
        service.evaluate(id, &snapshot).unwrap();
        assert_eq!(service.cache_stats(), CacheStats { hits: 1, misses: 1 });

        let revised = definition(
            "Inner",
            vec![Rule::new(Field::Title, Operator::Starts, "oth")],
        );
        service.update(id, "Recent", &revised, 0).unwrap();
        let changed = service.evaluate(id, &snapshot).unwrap();
        assert_eq!(changed[0].title.as_deref(), Some("Other"));
        assert_eq!(service.cache_stats().misses, 2);

        let next = ItemSnapshot::new(2, vec![movie("C:/lib/Arrival.mkv", "Arrival")]);
        assert!(service.evaluate(id, &next).unwrap().is_empty());
        assert_eq!(service.cache_stats().misses, 3);
    }

    #[test]
    fn stale_snapshot_is_rejected_without_touching_the_cache() {
        let service = SmartPlaylistService::default();
        let id = service
            .create("Recent", &definition("Inner", vec![]), 0)
            .unwrap()
            .id;
        let fresh = ItemSnapshot::new(2, arrivals().items);
        service.evaluate(id, &fresh).unwrap();

        let stale = ItemSnapshot::new(1, arrivals().items);
        assert!(matches!(
            service.evaluate(id, &stale),
            Err(Error::StaleSnapshot {
                expected: 2,
                got: 1,
                ..
            })
        ));
        assert!(matches!(
            service.preview(id, &stale),
            Err(Error::StaleSnapshot { .. })
        ));
        assert_eq!(service.cache_stats(), CacheStats { hits: 0, misses: 1 });
        assert!(service
            .evaluate(id, &ItemSnapshot::new(3, arrivals().items))
            .is_ok());
    }

    #[test]
    fn empty_results_are_cached_and_resolve_to_no_queue_entries() {
        let service = SmartPlaylistService::default();
        let id = service
            .create(
                "Missing",
                &definition(
                    "Inner",
                    vec![Rule::new(Field::Title, Operator::Eq, "Missing")],
                ),
                0,
            )
            .unwrap()
            .id;
        let snapshot = arrivals();

        assert!(service.evaluate(id, &snapshot).unwrap().is_empty());
        let preview = service.preview(id, &snapshot).unwrap();
        assert_eq!(
            (preview.total, preview.matched, preview.returned),
            (2, 0, 0)
        );
        assert!(service.queue_entries(id, &snapshot).unwrap().is_empty());
        assert_eq!(service.cache_stats().hits, 2);
    }

    #[test]
    fn kind_mapping_maps_library_series_to_show_queue_kind() {
        assert_eq!(
            EntryKind::from_library_kind("series"),
            Some(EntryKind::Show)
        );
        assert_eq!(
            EntryKind::from_library_kind(" SHOW "),
            Some(EntryKind::Show)
        );
        assert_eq!(
            EntryKind::from_library_kind("movie"),
            Some(EntryKind::Movie)
        );
        assert_eq!(
            EntryKind::from_library_kind("season"),
            Some(EntryKind::Season)
        );
        assert_eq!(
            EntryKind::from_library_kind("episode"),
            Some(EntryKind::Episode)
        );
        assert_eq!(EntryKind::from_library_kind("cartoon"), None);
        let episode = SmartItem {
            kind: MediaKind::Episode,
            ..movie("C:/lib/episode.mkv", "Episode")
        };
        assert_eq!(QueueEntry::from_smart(&episode).kind, EntryKind::Episode);
    }

    #[test]
    fn item_snapshot_attaches_supplied_watch_metadata() {
        let library = LibraryItem {
            path: PathBuf::from("C:/lib/Arrival.mkv"),
            kind: MediaKind::Movie,
            metadata: LocalMetadata {
                title: Some("Arrival".into()),
                ..Default::default()
            },
            metadata_issue: None,
            sidecars: Default::default(),
        };
        let snapshot = item_snapshot(
            4,
            vec![(
                library,
                WatchMetadata {
                    watched: true,
                    last_played: Some(9),
                    rating: Some(8.0),
                    date_added: Some(7),
                },
            )],
        );
        assert_eq!(snapshot.revision, 4);
        assert!(snapshot.items[0].watched);
        assert_eq!(snapshot.items[0].rating, Some(8.0));
        assert_eq!(snapshot.items[0].last_played, Some(9));
        assert_eq!(snapshot.items[0].date_added, Some(7));

        let service = SmartPlaylistService::default();
        let id = service
            .create(
                "Watched",
                &definition(
                    "Inner",
                    vec![Rule::new(Field::Watched, Operator::Eq, "true")],
                ),
                0,
            )
            .unwrap()
            .id;
        assert_eq!(service.evaluate(id, &snapshot).unwrap().len(), 1);
    }
}

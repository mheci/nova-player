//! Local-first SQLite storage for library metadata and playback progress.
//!
//! The DTOs here are deliberately small until the library foundation defines
//! its item model. Timestamps stored by the schema are Unix seconds.

use std::collections::HashSet;
use std::error::Error as StdError;
use std::fmt;
use std::path::Path;
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Database(rusqlite::Error),
    Invalid(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => error.fmt(f),
            Self::Invalid(message) => f.write_str(message),
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Invalid(_) => None,
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

pub(crate) const SCHEMA_VERSION: i64 = 4;
pub(crate) const MIGRATIONS: &[&str] = &[SCHEMA_V1, SCHEMA_V2, SCHEMA_V3, SCHEMA_V4];

const SCHEMA_V3: &str = r#"
CREATE TABLE provider_metadata (
    id INTEGER PRIMARY KEY,
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('movie', 'series', 'season', 'episode', 'other')),
    provider TEXT NOT NULL CHECK (length(trim(provider)) > 0),
    provider_id TEXT NOT NULL CHECK (length(trim(provider_id)) > 0),
    title TEXT,
    year INTEGER CHECK (year IS NULL OR year > 0),
    overview TEXT,
    rating REAL CHECK (rating IS NULL OR (rating >= 0.0 AND rating <= 10.0)),
    runtime_seconds INTEGER CHECK (runtime_seconds IS NULL OR runtime_seconds >= 0),
    genres TEXT NOT NULL DEFAULT '[]',
    poster_path TEXT,
    backdrop_path TEXT,
    fetched_at INTEGER NOT NULL CHECK (fetched_at >= 0),
    revision INTEGER NOT NULL CHECK (revision >= 1),
    is_active INTEGER NOT NULL DEFAULT 1 CHECK (is_active IN (0, 1)),
    UNIQUE (item_id, provider, provider_id)
) STRICT;

CREATE UNIQUE INDEX idx_provider_metadata_active
    ON provider_metadata(item_id, provider) WHERE is_active = 1;
CREATE INDEX idx_provider_metadata_lookup ON provider_metadata(provider, provider_id);

ALTER TABLE manual_matches ADD COLUMN kind TEXT NOT NULL DEFAULT 'movie'
    CHECK (kind IN ('movie', 'series', 'season', 'episode', 'other'));
ALTER TABLE manual_matches ADD COLUMN confidence INTEGER NOT NULL DEFAULT 100
    CHECK (confidence >= 0 AND confidence <= 100);
ALTER TABLE manual_matches ADD COLUMN revision INTEGER NOT NULL DEFAULT 1
    CHECK (revision >= 1);
"#;

/// Collections are keyed by library item ids (not paths, unlike the pure
/// `library_collections` model). Text bounds mirror that model and
/// `smart_playlists`; the extra unit in read `substr` bounds lets readers
/// detect an oversized stored value instead of truncating it into a valid one.
const SCHEMA_V4: &str = r#"
CREATE TABLE collections (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL COLLATE NOCASE UNIQUE
        CHECK (length(trim(name)) > 0 AND length(name) <= 120),
    description TEXT NOT NULL DEFAULT '' CHECK (length(description) <= 2000),
    color TEXT NOT NULL DEFAULT '' CHECK (length(color) <= 32),
    sort_order INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()) CHECK (created_at >= 0)
) STRICT;

CREATE TABLE collection_items (
    collection_id INTEGER NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    position INTEGER NOT NULL CHECK (position >= 0),
    PRIMARY KEY (collection_id, item_id)
) STRICT;
CREATE INDEX idx_collection_items_order ON collection_items(collection_id, position);
CREATE INDEX idx_collection_items_item ON collection_items(item_id);

CREATE TABLE smart_playlists (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL COLLATE NOCASE UNIQUE
        CHECK (length(trim(name)) > 0 AND length(name) <= 256),
    definition TEXT NOT NULL CHECK (length(definition) > 0 AND length(definition) <= 65536),
    sort_order INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()) CHECK (created_at >= 0)
) STRICT;
"#;

/// The kinds already accepted by `items.kind`; provider rows use the same set.
const KNOWN_KINDS: &[&str] = &["movie", "series", "season", "episode", "other"];
const MAX_KIND_BYTES: usize = 16;
const MAX_PROVIDER_BYTES: usize = 32;
const MAX_ID_BYTES: usize = 64;
const MAX_TEXT_BYTES: usize = 4096;
const MAX_PATH_BYTES: usize = 1024;
const MAX_GENRES_BYTES: usize = 4096;
const MAX_GENRES: usize = 32;
const MAX_GENRE_BYTES: usize = 64;
const MAX_COLLECTION_NAME_BYTES: usize = crate::library_collections::MAX_NAME_LEN;
const MAX_COLLECTION_DETAIL_BYTES: usize = crate::library_collections::MAX_DETAIL_LEN;
const MAX_COLLECTION_COLOR_BYTES: usize = crate::library_collections::MAX_SHORT_LEN;
const MAX_PLAYLIST_NAME_BYTES: usize = crate::smart_playlists::MAX_NAME_BYTES;
const MAX_PLAYLIST_DEFINITION_BYTES: usize = crate::smart_playlists::MAX_JSON_BYTES;

/// Bounded, ordered column list shared by every collection read. The `+1`
/// length lets [`collection_from_row`] reject an oversized stored value.
const COLLECTION_COLUMNS: &str = "id, substr(name, 1, 121), substr(description, 1, 2001), \
     substr(color, 1, 33), sort_order, created_at";
/// Bounded, ordered column list shared by every smart-playlist read.
const PLAYLIST_COLUMNS: &str =
    "id, substr(name, 1, 257), substr(definition, 1, 65537), sort_order, created_at";

/// Bounded, ordered column list shared by every snapshot read.
const SNAPSHOT_COLUMNS: &str = "substr(kind, 1, 16), substr(provider, 1, 32), \
     substr(provider_id, 1, 64), substr(title, 1, 4096), year, \
     substr(overview, 1, 4096), rating, runtime_seconds, substr(genres, 1, 4096), \
     substr(poster_path, 1, 1024), substr(backdrop_path, 1, 1024), fetched_at, revision";

/// A file the indexer could not find on its latest scan stays in `items` so its
/// watch state and manual matches survive a move or a temporarily unplugged disk.
const SCHEMA_V2: &str = r#"
ALTER TABLE items ADD COLUMN missing INTEGER NOT NULL DEFAULT 0 CHECK (missing IN (0, 1));
"#;

const SCHEMA_V1: &str = r#"
CREATE TABLE sources (
    id INTEGER PRIMARY KEY,
    path TEXT NOT NULL UNIQUE CHECK (length(trim(path)) > 0),
    name TEXT,
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

CREATE TABLE items (
    id INTEGER PRIMARY KEY,
    source_id INTEGER NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
    path TEXT NOT NULL CHECK (length(trim(path)) > 0),
    kind TEXT NOT NULL CHECK (kind IN ('movie', 'series', 'season', 'episode', 'other')),
    title TEXT,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
    UNIQUE (source_id, path)
) STRICT;

CREATE TABLE movies (
    item_id INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    original_title TEXT,
    year INTEGER CHECK (year IS NULL OR year > 0),
    overview TEXT,
    runtime_seconds INTEGER CHECK (runtime_seconds IS NULL OR runtime_seconds >= 0)
) STRICT;

CREATE TABLE series (
    item_id INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    original_title TEXT,
    overview TEXT,
    first_air_year INTEGER CHECK (first_air_year IS NULL OR first_air_year > 0),
    status TEXT
) STRICT;

CREATE TABLE seasons (
    id INTEGER PRIMARY KEY,
    series_id INTEGER NOT NULL REFERENCES series(item_id) ON DELETE CASCADE,
    number INTEGER NOT NULL CHECK (number >= 0),
    title TEXT,
    overview TEXT,
    UNIQUE (series_id, number)
) STRICT;

CREATE TABLE episodes (
    id INTEGER PRIMARY KEY,
    item_id INTEGER NOT NULL UNIQUE REFERENCES items(id) ON DELETE CASCADE,
    season_id INTEGER NOT NULL REFERENCES seasons(id) ON DELETE CASCADE,
    number INTEGER NOT NULL CHECK (number >= 0),
    title TEXT,
    overview TEXT,
    runtime_seconds INTEGER CHECK (runtime_seconds IS NULL OR runtime_seconds >= 0),
    air_date TEXT,
    UNIQUE (season_id, number)
) STRICT;

CREATE TABLE artwork (
    id INTEGER PRIMARY KEY,
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('poster', 'backdrop', 'fanart', 'thumb', 'logo')),
    path TEXT NOT NULL CHECK (length(trim(path)) > 0),
    is_primary INTEGER NOT NULL DEFAULT 0 CHECK (is_primary IN (0, 1)),
    UNIQUE (item_id, kind, path)
) STRICT;

CREATE TABLE provider_ids (
    id INTEGER PRIMARY KEY,
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    provider TEXT NOT NULL CHECK (length(trim(provider)) > 0),
    provider_id TEXT NOT NULL CHECK (length(trim(provider_id)) > 0),
    UNIQUE (item_id, provider, provider_id)
) STRICT;

CREATE TABLE manual_matches (
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    provider TEXT NOT NULL CHECK (length(trim(provider)) > 0),
    provider_id TEXT NOT NULL CHECK (length(trim(provider_id)) > 0),
    selected_at INTEGER NOT NULL DEFAULT (unixepoch()) CHECK (selected_at >= 0),
    PRIMARY KEY (item_id, provider)
) STRICT;

CREATE TABLE watch_state (
    item_id INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
    position_seconds REAL NOT NULL CHECK (position_seconds >= 0.0),
    duration_seconds REAL CHECK (duration_seconds IS NULL OR duration_seconds >= 0.0),
    playback_speed REAL NOT NULL DEFAULT 1.0 CHECK (playback_speed > 0.0),
    completed INTEGER NOT NULL DEFAULT 0 CHECK (completed IN (0, 1)),
    last_played_at INTEGER NOT NULL DEFAULT (unixepoch()) CHECK (last_played_at >= 0)
) STRICT;

CREATE INDEX idx_sources_enabled ON sources(enabled);
CREATE INDEX idx_items_source_kind_title ON items(source_id, kind, title);
CREATE INDEX idx_movies_year_title ON movies(year, title);
CREATE INDEX idx_series_title ON series(title);
CREATE INDEX idx_artwork_item_kind ON artwork(item_id, kind);
CREATE UNIQUE INDEX idx_artwork_one_primary ON artwork(item_id, kind) WHERE is_primary = 1;
CREATE INDEX idx_provider_ids_lookup ON provider_ids(provider, provider_id);
CREATE INDEX idx_manual_matches_lookup ON manual_matches(provider, provider_id);
CREATE INDEX idx_watch_state_history ON watch_state(last_played_at DESC);
"#;

#[derive(Debug)]
pub struct LibraryDb {
    connection: Connection,
}

impl LibraryDb {
    /// Open or create a database and atomically apply pending schema migrations.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mut connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch("PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;")?;
        let journal_mode: String =
            connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            return Err(Error::Invalid(format!(
                "could not enable SQLite WAL mode (got {journal_mode})"
            )));
        }
        migrate(&mut connection)?;
        Ok(Self { connection })
    }

    /// Shared connection access for crate-local adapters that need one
    /// transaction spanning several writes (e.g. a watch-state batch).
    pub(crate) fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn upsert_source(&self, source: SourceInput) -> Result<Source> {
        self.connection
            .query_row(
                "INSERT INTO sources (path, name, enabled)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(path) DO UPDATE SET
                     name = excluded.name,
                     enabled = excluded.enabled,
                     updated_at = unixepoch()
                 RETURNING id, path, name, enabled",
                params![source.path, source.name, source.enabled],
                source_from_row,
            )
            .map_err(Error::from)
    }

    pub fn source(&self, id: i64) -> Result<Option<Source>> {
        self.connection
            .query_row(
                "SELECT id, path, name, enabled FROM sources WHERE id = ?1",
                params![id],
                source_from_row,
            )
            .optional()
            .map_err(Error::from)
    }

    pub fn sources(&self) -> Result<Vec<Source>> {
        let mut statement = self
            .connection
            .prepare("SELECT id, path, name, enabled FROM sources ORDER BY path")?;
        let rows = statement.query_map([], source_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    pub fn update_source(&self, source: &Source) -> Result<bool> {
        let changed = self.connection.execute(
            "UPDATE sources
             SET path = ?2, name = ?3, enabled = ?4, updated_at = unixepoch()
             WHERE id = ?1",
            params![
                source.id,
                source.path.as_str(),
                source.name.as_deref(),
                source.enabled
            ],
        )?;
        Ok(changed != 0)
    }

    pub fn delete_source(&self, id: i64) -> Result<bool> {
        let changed = self
            .connection
            .execute("DELETE FROM sources WHERE id = ?1", params![id])?;
        Ok(changed != 0)
    }

    pub fn upsert_item(&self, item: ItemInput) -> Result<Item> {
        self.connection
            .query_row(
                "INSERT INTO items (source_id, path, kind, title)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(source_id, path) DO UPDATE SET
                     kind = excluded.kind,
                     title = excluded.title,
                     updated_at = unixepoch()
                 RETURNING id, source_id, path, kind, title",
                params![item.source_id, item.path, item.kind, item.title],
                item_from_row,
            )
            .map_err(Error::from)
    }

    pub fn item(&self, id: i64) -> Result<Option<Item>> {
        self.connection
            .query_row(
                "SELECT id, source_id, path, kind, title FROM items WHERE id = ?1",
                params![id],
                item_from_row,
            )
            .optional()
            .map_err(Error::from)
    }

    /// Resolve a library path to its item id for enrichment storage. Paths are
    /// unique per source; the lowest id wins if a stale duplicate survives.
    pub fn item_id_for_path(&self, path: &str) -> Result<Option<i64>> {
        self.connection
            .query_row(
                "SELECT id FROM items WHERE path = ?1 ORDER BY id LIMIT 1",
                params![path],
                |row| row.get(0),
            )
            .optional()
            .map_err(Error::from)
    }

    pub fn items(&self) -> Result<Vec<Item>> {
        let mut statement = self
            .connection
            .prepare("SELECT id, source_id, path, kind, title FROM items ORDER BY id")?;
        let rows = statement.query_map([], item_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    pub fn update_item(&self, item: &Item) -> Result<bool> {
        let changed = self.connection.execute(
            "UPDATE items
             SET source_id = ?2, path = ?3, kind = ?4, title = ?5, updated_at = unixepoch()
             WHERE id = ?1",
            params![
                item.id,
                item.source_id,
                item.path.as_str(),
                item.kind.as_str(),
                item.title.as_deref()
            ],
        )?;
        Ok(changed != 0)
    }

    pub fn delete_item(&self, id: i64) -> Result<bool> {
        let changed = self
            .connection
            .execute("DELETE FROM items WHERE id = ?1", params![id])?;
        Ok(changed != 0)
    }

    /// Flag an item as missing or present again instead of deleting it.
    pub fn set_item_missing(&self, id: i64, missing: bool) -> Result<bool> {
        let changed = self.connection.execute(
            "UPDATE items SET missing = ?2, updated_at = unixepoch() WHERE id = ?1",
            params![id, missing],
        )?;
        Ok(changed != 0)
    }

    pub fn is_item_missing(&self, id: i64) -> Result<Option<bool>> {
        self.connection
            .query_row(
                "SELECT missing FROM items WHERE id = ?1",
                params![id],
                |row| row.get::<_, i64>(0).map(|value| value != 0),
            )
            .optional()
            .map_err(Error::from)
    }

    pub fn save_watch_state(&self, item_id: i64, state: &WatchState) -> Result<()> {
        if !state.position_seconds.is_finite() || state.position_seconds < 0.0 {
            return Err(Error::Invalid(
                "watch position must be finite and non-negative".into(),
            ));
        }
        if state
            .duration_seconds
            .is_some_and(|duration| !duration.is_finite() || duration < 0.0)
        {
            return Err(Error::Invalid(
                "watch duration must be finite and non-negative".into(),
            ));
        }
        if !state.playback_speed.is_finite() || state.playback_speed <= 0.0 {
            return Err(Error::Invalid(
                "watch playback speed must be finite and positive".into(),
            ));
        }
        if state.last_played_at < 0 {
            return Err(Error::Invalid(
                "watch timestamp must be non-negative".into(),
            ));
        }
        self.connection.execute(
            "INSERT INTO watch_state
                 (item_id, position_seconds, duration_seconds, playback_speed, completed, last_played_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(item_id) DO UPDATE SET
                 position_seconds = excluded.position_seconds,
                 duration_seconds = excluded.duration_seconds,
                 playback_speed = excluded.playback_speed,
                 completed = excluded.completed,
                 last_played_at = excluded.last_played_at",
            params![
                item_id,
                state.position_seconds,
                state.duration_seconds,
                state.playback_speed,
                state.completed,
                state.last_played_at
            ],
        )?;
        Ok(())
    }

    pub fn load_watch_state(&self, item_id: i64) -> Result<Option<WatchState>> {
        self.connection
            .query_row(
                "SELECT position_seconds, duration_seconds, playback_speed, completed, last_played_at
                 FROM watch_state WHERE item_id = ?1",
                params![item_id],
                |row| {
                    Ok(WatchState {
                        position_seconds: row.get(0)?,
                        duration_seconds: row.get(1)?,
                        playback_speed: row.get(2)?,
                        completed: row.get(3)?,
                        last_played_at: row.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(Error::from)
    }

    /// Store one active provider snapshot per item and provider. A later fetch
    /// for the same provider updates the row in place; a different provider ID
    /// deactivates the old row so the previous snapshot stays available.
    pub fn save_provider_metadata(&self, item_id: i64, value: &ProviderMetadata) -> Result<()> {
        validate_kind(&value.kind)?;
        let provider = safe_text(&value.provider, MAX_PROVIDER_BYTES)?;
        let provider_id = safe_text(&value.provider_id, MAX_ID_BYTES)?;
        let title = optional_text(value.title.as_deref(), MAX_TEXT_BYTES)?;
        let overview = optional_text(value.overview.as_deref(), MAX_TEXT_BYTES)?;
        let poster_path = optional_text(value.poster_path.as_deref(), MAX_PATH_BYTES)?;
        let backdrop_path = optional_text(value.backdrop_path.as_deref(), MAX_PATH_BYTES)?;
        if value.year.is_some_and(|year| year <= 0) {
            return Err(Error::Invalid("metadata year must be positive".into()));
        }
        if value
            .rating
            .is_some_and(|rating| !rating.is_finite() || !(0.0..=10.0).contains(&rating))
        {
            return Err(Error::Invalid(
                "metadata rating must be between 0 and 10".into(),
            ));
        }
        if value.runtime_seconds.is_some_and(|runtime| runtime < 0) {
            return Err(Error::Invalid(
                "metadata runtime must be non-negative".into(),
            ));
        }
        if value.fetched_at < 0 || value.revision < 1 {
            return Err(Error::Invalid(
                "metadata timestamp must be non-negative and revision positive".into(),
            ));
        }
        let genres = encode_genres(&value.genres)?;

        let transaction = self.connection.unchecked_transaction()?;
        transaction.execute(
            "UPDATE provider_metadata SET is_active = 0
             WHERE item_id = ?1 AND provider = ?2 AND provider_id <> ?3 AND is_active = 1",
            params![item_id, provider, provider_id],
        )?;
        transaction.execute(
            "INSERT INTO provider_metadata
                 (item_id, kind, provider, provider_id, title, year, overview, rating,
                  runtime_seconds, genres, poster_path, backdrop_path, fetched_at, revision)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(item_id, provider, provider_id) DO UPDATE SET
                 kind = excluded.kind,
                 title = excluded.title,
                 year = excluded.year,
                 overview = excluded.overview,
                 rating = excluded.rating,
                 runtime_seconds = excluded.runtime_seconds,
                 genres = excluded.genres,
                 poster_path = excluded.poster_path,
                 backdrop_path = excluded.backdrop_path,
                 fetched_at = excluded.fetched_at,
                 revision = excluded.revision,
                 is_active = 1",
            params![
                item_id,
                value.kind,
                provider,
                provider_id,
                title,
                value.year,
                overview,
                value.rating,
                value.runtime_seconds,
                genres,
                poster_path,
                backdrop_path,
                value.fetched_at,
                value.revision
            ],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn load_provider_metadata(
        &self,
        item_id: i64,
        provider: &str,
        provider_id: &str,
    ) -> Result<Option<ProviderMetadata>> {
        let sql = format!(
            "SELECT {SNAPSHOT_COLUMNS} FROM provider_metadata
             WHERE item_id = ?1 AND provider = ?2 AND provider_id = ?3 AND is_active = 1 LIMIT 1"
        );
        self.connection
            .query_row(
                &sql,
                params![item_id, provider, provider_id],
                snapshot_from_row,
            )
            .optional()
            .map_err(Error::from)
    }

    /// The snapshot the user chose, or the most recently fetched active one.
    /// A manual match with no snapshot yields no metadata rather than silently
    /// falling back to a different provider.
    pub fn active_provider_metadata(&self, item_id: i64) -> Result<Option<ProviderMetadata>> {
        if let Some(matched) = self.load_manual_match(item_id)? {
            let sql = format!(
                "SELECT {SNAPSHOT_COLUMNS} FROM provider_metadata
                 WHERE item_id = ?1 AND provider = ?2 AND provider_id = ?3 AND is_active = 1 LIMIT 1"
            );
            return self
                .connection
                .query_row(
                    &sql,
                    params![item_id, matched.provider, matched.provider_id],
                    snapshot_from_row,
                )
                .optional()
                .map_err(Error::from);
        }
        let sql = format!(
            "SELECT {SNAPSHOT_COLUMNS} FROM provider_metadata
             WHERE item_id = ?1 AND is_active = 1
             ORDER BY fetched_at DESC, revision DESC, provider LIMIT 1"
        );
        self.connection
            .query_row(&sql, params![item_id], snapshot_from_row)
            .optional()
            .map_err(Error::from)
    }

    /// Save the item's manual override. It is keyed by item and provider, so
    /// refreshing candidates or updating the item never drops it.
    pub fn save_manual_match(&self, item_id: i64, value: &ManualMatch) -> Result<()> {
        validate_kind(&value.kind)?;
        let provider = safe_text(&value.provider, MAX_PROVIDER_BYTES)?;
        let provider_id = safe_text(&value.provider_id, MAX_ID_BYTES)?;
        if value.confidence > 100 || value.revision < 1 {
            return Err(Error::Invalid(
                "manual match confidence must be 0-100 and revision positive".into(),
            ));
        }
        self.connection.execute(
            "INSERT INTO manual_matches
                 (item_id, provider, provider_id, kind, confidence, revision, selected_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, unixepoch())
             ON CONFLICT(item_id, provider) DO UPDATE SET
                 provider_id = excluded.provider_id,
                 kind = excluded.kind,
                 confidence = excluded.confidence,
                 revision = excluded.revision,
                 selected_at = unixepoch()",
            params![
                item_id,
                provider,
                provider_id,
                value.kind,
                i64::from(value.confidence),
                value.revision
            ],
        )?;
        Ok(())
    }

    pub fn load_manual_match(&self, item_id: i64) -> Result<Option<ManualMatch>> {
        self.connection
            .query_row(
                "SELECT substr(kind, 1, 16), substr(provider, 1, 32),
                        substr(provider_id, 1, 64), confidence, revision
                 FROM manual_matches WHERE item_id = ?1
                 ORDER BY selected_at DESC, revision DESC, provider LIMIT 1",
                params![item_id],
                manual_match_from_row,
            )
            .optional()
            .map_err(Error::from)
    }

    pub fn clear_manual_match(&self, item_id: i64) -> Result<bool> {
        let changed = self.connection.execute(
            "DELETE FROM manual_matches WHERE item_id = ?1",
            params![item_id],
        )?;
        Ok(changed != 0)
    }

    pub fn create_collection(&self, input: CollectionInput) -> Result<Collection> {
        let (name, description, color) =
            clean_collection_fields(&input.name, &input.description, &input.color)?;
        self.connection
            .query_row(
                "INSERT INTO collections (name, description, color, sort_order)
                 VALUES (?1, ?2, ?3, ?4)
                 RETURNING id, name, description, color, sort_order, created_at",
                params![name, description, color, input.sort_order],
                collection_from_row,
            )
            .map_err(Error::from)
    }

    pub fn collections(&self) -> Result<Vec<Collection>> {
        let sql =
            format!("SELECT {COLLECTION_COLUMNS} FROM collections ORDER BY sort_order, name, id");
        let mut statement = self.connection.prepare(&sql)?;
        let rows = statement.query_map([], collection_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    pub fn collection(&self, id: i64) -> Result<Option<Collection>> {
        let sql = format!("SELECT {COLLECTION_COLUMNS} FROM collections WHERE id = ?1");
        self.connection
            .query_row(&sql, params![id], collection_from_row)
            .optional()
            .map_err(Error::from)
    }

    /// One collection and its member item ids in display order.
    pub fn collection_with_items(&self, id: i64) -> Result<Option<CollectionWithItems>> {
        let Some(collection) = self.collection(id)? else {
            return Ok(None);
        };
        let limit = crate::library_collections::MAX_ITEMS_PER_COLLECTION as i64 + 1;
        let mut statement = self.connection.prepare(
            "SELECT item_id FROM collection_items WHERE collection_id = ?1
             ORDER BY position, item_id LIMIT ?2",
        )?;
        let rows = statement.query_map(params![id, limit], |row| row.get::<_, i64>(0))?;
        let mut item_ids = Vec::new();
        for row in rows {
            item_ids.push(row?);
        }
        if item_ids.len() > crate::library_collections::MAX_ITEMS_PER_COLLECTION {
            return Err(Error::Invalid("collection has too many items".into()));
        }
        Ok(Some(CollectionWithItems {
            collection,
            item_ids,
        }))
    }

    pub fn update_collection(&self, collection: &Collection) -> Result<bool> {
        let (name, description, color) =
            clean_collection_fields(&collection.name, &collection.description, &collection.color)?;
        let changed = self.connection.execute(
            "UPDATE collections SET name = ?2, description = ?3, color = ?4,
                 sort_order = ?5 WHERE id = ?1",
            params![
                collection.id,
                name,
                description,
                color,
                collection.sort_order
            ],
        )?;
        Ok(changed != 0)
    }

    pub fn delete_collection(&self, id: i64) -> Result<bool> {
        let changed = self
            .connection
            .execute("DELETE FROM collections WHERE id = ?1", params![id])?;
        Ok(changed != 0)
    }

    /// Adds an item at the end of a collection. Returns `false` when the item
    /// is already a member; membership is unique per collection.
    pub fn add_collection_item(&self, collection_id: i64, item_id: i64) -> Result<bool> {
        let count: i64 = self.connection.query_row(
            "SELECT count(*) FROM collection_items WHERE collection_id = ?1",
            params![collection_id],
            |row| row.get(0),
        )?;
        if count >= crate::library_collections::MAX_ITEMS_PER_COLLECTION as i64 {
            return Err(Error::Invalid("collection is full".into()));
        }
        let next: i64 = self.connection.query_row(
            "SELECT COALESCE(MAX(position) + 1, 0) FROM collection_items WHERE collection_id = ?1",
            params![collection_id],
            |row| row.get(0),
        )?;
        let changed = self.connection.execute(
            "INSERT INTO collection_items (collection_id, item_id, position)
             VALUES (?1, ?2, ?3) ON CONFLICT(collection_id, item_id) DO NOTHING",
            params![collection_id, item_id, next],
        )?;
        Ok(changed != 0)
    }

    pub fn remove_collection_item(&self, collection_id: i64, item_id: i64) -> Result<bool> {
        let changed = self.connection.execute(
            "DELETE FROM collection_items WHERE collection_id = ?1 AND item_id = ?2",
            params![collection_id, item_id],
        )?;
        Ok(changed != 0)
    }

    /// Replace the whole display order. The supplied ids must be the exact,
    /// deduplicated membership; all position writes commit together.
    pub fn reorder_collection_items(&self, collection_id: i64, item_ids: &[i64]) -> Result<()> {
        if item_ids.len() > crate::library_collections::MAX_ITEMS_PER_COLLECTION {
            return Err(Error::Invalid("collection has too many items".into()));
        }
        let mut requested = HashSet::with_capacity(item_ids.len());
        for item_id in item_ids {
            if !requested.insert(*item_id) {
                return Err(Error::Invalid("duplicate item in collection order".into()));
            }
        }
        // `&self` API, as in `save_provider_metadata`: the connection is owned
        // here and all position writes commit together or not at all.
        let transaction = self.connection.unchecked_transaction()?;
        let mut statement = transaction.prepare(
            "SELECT item_id FROM collection_items WHERE collection_id = ?1 ORDER BY position, item_id",
        )?;
        let rows = statement.query_map(params![collection_id], |row| row.get::<_, i64>(0))?;
        let mut current = Vec::new();
        for row in rows {
            current.push(row?);
        }
        drop(statement);
        if current.len() != requested.len() || !current.iter().all(|id| requested.contains(id)) {
            return Err(Error::Invalid(
                "order does not match collection membership".into(),
            ));
        }
        for (position, item_id) in item_ids.iter().enumerate() {
            let changed = transaction.execute(
                "UPDATE collection_items SET position = ?3
                 WHERE collection_id = ?1 AND item_id = ?2",
                params![collection_id, *item_id, position as i64],
            )?;
            if changed == 0 {
                return Err(Error::Invalid("order lost a collection item".into()));
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Insert or update a definition by name. The definition is validated with
    /// [`crate::smart_playlists::import_json`] before it reaches the database.
    pub fn save_smart_playlist(&self, input: SmartPlaylistInput) -> Result<SmartPlaylist> {
        let name = safe_text(&input.name, MAX_PLAYLIST_NAME_BYTES)?;
        crate::smart_playlists::import_json(&input.definition).map_err(Error::Invalid)?;
        self.connection
            .query_row(
                "INSERT INTO smart_playlists (name, definition, sort_order)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(name) DO UPDATE SET
                     definition = excluded.definition,
                     sort_order = excluded.sort_order
                 RETURNING id, name, definition, sort_order, created_at",
                params![name, input.definition, input.sort_order],
                smart_playlist_from_row,
            )
            .map_err(Error::from)
    }

    pub fn smart_playlist(&self, id: i64) -> Result<Option<SmartPlaylist>> {
        let sql = format!("SELECT {PLAYLIST_COLUMNS} FROM smart_playlists WHERE id = ?1");
        self.connection
            .query_row(&sql, params![id], smart_playlist_from_row)
            .optional()
            .map_err(Error::from)
    }

    pub fn smart_playlists(&self) -> Result<Vec<SmartPlaylist>> {
        let sql =
            format!("SELECT {PLAYLIST_COLUMNS} FROM smart_playlists ORDER BY sort_order, name, id");
        let mut statement = self.connection.prepare(&sql)?;
        let rows = statement.query_map([], smart_playlist_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    pub fn delete_smart_playlist(&self, id: i64) -> Result<bool> {
        let changed = self
            .connection
            .execute("DELETE FROM smart_playlists WHERE id = ?1", params![id])?;
        Ok(changed != 0)
    }
}

fn migrate(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut version: i64 = transaction.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(Error::Invalid(format!(
            "library schema version {version} is newer than supported version {SCHEMA_VERSION}"
        )));
    }
    for (index, migration) in MIGRATIONS.iter().enumerate() {
        let target = index as i64 + 1;
        if version < target {
            transaction.execute_batch(migration)?;
            transaction.pragma_update(None, "user_version", target)?;
            version = target;
        }
    }
    transaction.commit()?;
    Ok(())
}

/// Database collection record. Membership uses library item ids, unlike the
/// path-based `library_collections::Collection` model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collection {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub color: String,
    pub sort_order: i64,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionInput {
    pub name: String,
    pub description: String,
    pub color: String,
    pub sort_order: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionWithItems {
    pub collection: Collection,
    pub item_ids: Vec<i64>,
}

/// Database smart-playlist record. `definition` is the versioned JSON written
/// by `smart_playlists::export_json`, validated on every read and write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmartPlaylist {
    pub id: i64,
    pub name: String,
    pub definition: String,
    pub sort_order: i64,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmartPlaylistInput {
    pub name: String,
    pub definition: String,
    pub sort_order: i64,
}

fn clean_collection_fields(
    name: &str,
    description: &str,
    color: &str,
) -> Result<(String, String, String)> {
    Ok((
        safe_text(name, MAX_COLLECTION_NAME_BYTES)?,
        safe_or_empty(description, MAX_COLLECTION_DETAIL_BYTES)?,
        safe_or_empty(color, MAX_COLLECTION_COLOR_BYTES)?,
    ))
}

fn collection_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Collection> {
    let created_at: i64 = row.get(5)?;
    if created_at < 0 {
        return Err(conversion_error(5, "invalid timestamp"));
    }
    Ok(Collection {
        id: row.get(0)?,
        name: read_required(row, 1, MAX_COLLECTION_NAME_BYTES)?,
        description: read_text(row, 2, MAX_COLLECTION_DETAIL_BYTES)?.unwrap_or_default(),
        color: read_text(row, 3, MAX_COLLECTION_COLOR_BYTES)?.unwrap_or_default(),
        sort_order: row.get(4)?,
        created_at,
    })
}

fn smart_playlist_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SmartPlaylist> {
    let created_at: i64 = row.get(4)?;
    if created_at < 0 {
        return Err(conversion_error(4, "invalid timestamp"));
    }
    let definition = read_required(row, 2, MAX_PLAYLIST_DEFINITION_BYTES)?;
    crate::smart_playlists::import_json(&definition)
        .map_err(|_| conversion_error(2, "invalid smart playlist definition"))?;
    Ok(SmartPlaylist {
        id: row.get(0)?,
        name: read_required(row, 1, MAX_PLAYLIST_NAME_BYTES)?,
        definition,
        sort_order: row.get(3)?,
        created_at,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceInput {
    pub path: String,
    pub name: Option<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub id: i64,
    pub path: String,
    pub name: Option<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemInput {
    pub source_id: i64,
    pub path: String,
    pub kind: String,
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub id: i64,
    pub source_id: i64,
    pub path: String,
    pub kind: String,
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WatchState {
    pub position_seconds: f64,
    pub duration_seconds: Option<f64>,
    pub playback_speed: f64,
    pub completed: bool,
    pub last_played_at: i64,
}

fn source_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Source> {
    Ok(Source {
        id: row.get(0)?,
        path: row.get(1)?,
        name: row.get(2)?,
        enabled: row.get(3)?,
    })
}

fn item_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Item> {
    Ok(Item {
        id: row.get(0)?,
        source_id: row.get(1)?,
        path: row.get(2)?,
        kind: row.get(3)?,
        title: row.get(4)?,
    })
}

/// Provider-relative artwork paths only; never a URL, key or credential.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderMetadata {
    pub kind: String,
    pub provider: String,
    pub provider_id: String,
    pub title: Option<String>,
    pub year: Option<i64>,
    pub overview: Option<String>,
    pub rating: Option<f64>,
    pub runtime_seconds: Option<i64>,
    pub genres: Vec<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub fetched_at: i64,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualMatch {
    pub kind: String,
    pub provider: String,
    pub provider_id: String,
    pub confidence: u8,
    pub revision: i64,
}

fn validate_kind(kind: &str) -> Result<()> {
    if KNOWN_KINDS.contains(&kind) {
        Ok(())
    } else {
        Err(Error::Invalid("unknown metadata kind".into()))
    }
}

/// Strip control characters, then reject anything resembling a URL or secret.
fn safe_text(value: &str, max: usize) -> Result<String> {
    let mut text = String::with_capacity(value.len());
    for ch in value.chars() {
        if !ch.is_control() {
            text.push(ch);
        }
    }
    let text = text.trim();
    let lower = text.to_ascii_lowercase();
    if text.is_empty()
        || text.len() > max
        || text.contains("://")
        || text.contains('@')
        || lower.contains("api_key")
        || lower.contains("apikey=")
        || lower.contains("token=")
        || lower.contains("secret=")
    {
        return Err(Error::Invalid("unsafe or oversized enrichment text".into()));
    }
    Ok(text.to_owned())
}

fn optional_text(value: Option<&str>, max: usize) -> Result<Option<String>> {
    value.map(|text| safe_text(text, max)).transpose()
}

fn safe_or_empty(value: &str, max: usize) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        Ok(String::new())
    } else {
        safe_text(trimmed, max)
    }
}

fn encode_genres(genres: &[String]) -> Result<String> {
    if genres.len() > MAX_GENRES {
        return Err(Error::Invalid("too many genres".into()));
    }
    let cleaned: Vec<String> = genres
        .iter()
        .map(|genre| safe_text(genre, MAX_GENRE_BYTES))
        .collect::<Result<_>>()?;
    let json = serde_json::to_string(&cleaned)
        .map_err(|_| Error::Invalid("genres could not be encoded".into()))?;
    if json.len() > MAX_GENRES_BYTES {
        return Err(Error::Invalid("genres exceed the size limit".into()));
    }
    Ok(json)
}

fn conversion_error(index: usize, message: &'static str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            message,
        )),
    )
}

fn read_text(
    row: &rusqlite::Row<'_>,
    index: usize,
    max: usize,
) -> rusqlite::Result<Option<String>> {
    let value: Option<String> = row.get(index)?;
    if value.as_ref().is_some_and(|text| text.len() > max) {
        return Err(conversion_error(index, "text exceeds its bound"));
    }
    Ok(value)
}

fn read_required(row: &rusqlite::Row<'_>, index: usize, max: usize) -> rusqlite::Result<String> {
    read_text(row, index, max)?
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| conversion_error(index, "empty text"))
}

fn read_genres(raw: &str) -> rusqlite::Result<Vec<String>> {
    let genres: Vec<String> = serde_json::from_str(raw)
        .map_err(|_| conversion_error(8, "genres are not a JSON string array"))?;
    if genres.len() > MAX_GENRES {
        return Err(conversion_error(8, "too many genres"));
    }
    for genre in &genres {
        if genre.trim().is_empty() || genre.len() > MAX_GENRE_BYTES {
            return Err(conversion_error(8, "invalid genre"));
        }
    }
    Ok(genres)
}

fn read_kind(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<String> {
    let kind = read_required(row, index, MAX_KIND_BYTES)?;
    if !KNOWN_KINDS.contains(&kind.as_str()) {
        return Err(conversion_error(index, "unknown metadata kind"));
    }
    Ok(kind)
}

fn snapshot_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProviderMetadata> {
    let year = row.get::<_, Option<i64>>(4)?;
    if year.is_some_and(|year| year <= 0) {
        return Err(conversion_error(4, "invalid year"));
    }
    let rating = row.get::<_, Option<f64>>(6)?;
    if rating.is_some_and(|rating| !rating.is_finite() || !(0.0..=10.0).contains(&rating)) {
        return Err(conversion_error(6, "invalid rating"));
    }
    let runtime_seconds = row.get::<_, Option<i64>>(7)?;
    if runtime_seconds.is_some_and(|runtime| runtime < 0) {
        return Err(conversion_error(7, "invalid runtime"));
    }
    let fetched_at: i64 = row.get(11)?;
    let revision: i64 = row.get(12)?;
    if fetched_at < 0 || revision < 1 {
        return Err(conversion_error(11, "invalid timestamp or revision"));
    }
    Ok(ProviderMetadata {
        kind: read_kind(row, 0)?,
        provider: read_required(row, 1, MAX_PROVIDER_BYTES)?,
        provider_id: read_required(row, 2, MAX_ID_BYTES)?,
        title: read_text(row, 3, MAX_TEXT_BYTES)?,
        year,
        overview: read_text(row, 5, MAX_TEXT_BYTES)?,
        rating,
        runtime_seconds,
        genres: read_genres(&read_required(row, 8, MAX_GENRES_BYTES)?)?,
        poster_path: read_text(row, 9, MAX_PATH_BYTES)?,
        backdrop_path: read_text(row, 10, MAX_PATH_BYTES)?,
        fetched_at,
        revision,
    })
}

fn manual_match_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ManualMatch> {
    let confidence: i64 = row.get(3)?;
    let confidence =
        u8::try_from(confidence).map_err(|_| conversion_error(3, "invalid confidence"))?;
    let revision: i64 = row.get(4)?;
    if confidence > 100 || revision < 1 {
        return Err(conversion_error(3, "invalid confidence or revision"));
    }
    Ok(ManualMatch {
        kind: read_kind(row, 0)?,
        provider: read_required(row, 1, MAX_PROVIDER_BYTES)?,
        provider_id: read_required(row, 2, MAX_ID_BYTES)?,
        confidence,
        revision,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDb {
        path: PathBuf,
        dir: PathBuf,
    }

    impl TempDb {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "nova-library-db-test-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self {
                path: dir.join("library.sqlite3"),
                dir,
            }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn source_input(path: &str) -> SourceInput {
        SourceInput {
            path: path.into(),
            name: None,
            enabled: true,
        }
    }

    fn item_input(source_id: i64, path: &str, kind: &str) -> ItemInput {
        ItemInput {
            source_id,
            path: path.into(),
            kind: kind.into(),
            title: None,
        }
    }

    fn table_count(connection: &Connection, table: &str) -> i64 {
        connection
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    #[test]
    fn migration_is_idempotent_and_enables_connection_pragmas() {
        let temp = TempDb::new("migration");
        let db = LibraryDb::open(temp.path()).unwrap();
        let version: i64 = db
            .connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let mut statement = db
            .connection
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .unwrap();
        let tables: Vec<String> = statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert_eq!(
            tables,
            vec![
                "artwork",
                "collection_items",
                "collections",
                "episodes",
                "items",
                "manual_matches",
                "movies",
                "provider_ids",
                "provider_metadata",
                "seasons",
                "series",
                "smart_playlists",
                "sources",
                "watch_state",
            ]
        );
        drop(statement);

        let journal_mode: String = db
            .connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        let foreign_keys: i64 = db
            .connection
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        let busy_timeout: i64 = db
            .connection
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode, "wal");
        assert_eq!(foreign_keys, 1);
        assert_eq!(busy_timeout, 5000);

        let source = db.upsert_source(source_input("C:\\Media")).unwrap();
        drop(db);
        let db = LibraryDb::open(temp.path()).unwrap();
        assert_eq!(db.source(source.id).unwrap(), Some(source.clone()));
        assert_eq!(db.sources().unwrap(), vec![source]);
    }

    #[test]
    fn migration_failure_rolls_back_the_whole_schema() {
        let temp = TempDb::new("rollback");
        let connection = Connection::open(temp.path()).unwrap();
        connection
            .execute_batch("CREATE TABLE watch_state (marker TEXT);")
            .unwrap();
        drop(connection);

        let error = LibraryDb::open(temp.path()).unwrap_err();
        assert!(error.to_string().contains("watch_state"));

        let connection = Connection::open(temp.path()).unwrap();
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        let sources: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'sources'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, 0);
        assert_eq!(sources, 0);
        assert_eq!(table_count(&connection, "watch_state"), 0);
    }

    #[test]
    fn sources_and_items_support_upsert_read_update_and_delete() {
        let temp = TempDb::new("crud");
        let db = LibraryDb::open(temp.path()).unwrap();
        let mut source = db
            .upsert_source(SourceInput {
                path: "C:\\Media".into(),
                name: Some("Media".into()),
                enabled: true,
            })
            .unwrap();
        let updated = db
            .upsert_source(SourceInput {
                path: source.path.clone(),
                name: Some("Disabled".into()),
                enabled: false,
            })
            .unwrap();
        assert_eq!(updated.id, source.id);
        assert_eq!(updated.name.as_deref(), Some("Disabled"));
        assert!(!updated.enabled);

        source.path = "D:\\Media".into();
        source.name = Some("Moved".into());
        source.enabled = true;
        assert!(db.update_source(&source).unwrap());
        assert_eq!(db.source(source.id).unwrap(), Some(source.clone()));
        assert!(!db
            .update_source(&Source {
                id: 999,
                ..source.clone()
            })
            .unwrap());

        let second = db.upsert_source(source_input("C:\\Other")).unwrap();
        assert!(db
            .update_source(&Source {
                path: second.path.clone(),
                ..source.clone()
            })
            .is_err());
        let mut item = db
            .upsert_item(ItemInput {
                source_id: source.id,
                path: "movie.mkv".into(),
                kind: "movie".into(),
                title: Some("Movie".into()),
            })
            .unwrap();
        let updated = db
            .upsert_item(ItemInput {
                source_id: source.id,
                path: item.path.clone(),
                kind: "episode".into(),
                title: Some("Episode".into()),
            })
            .unwrap();
        assert_eq!(updated.id, item.id);
        assert_eq!(updated.kind, "episode");

        item.source_id = second.id;
        item.path = "moved.mkv".into();
        item.title = Some("Moved".into());
        assert!(db.update_item(&item).unwrap());
        assert_eq!(db.item(item.id).unwrap(), Some(item.clone()));
        assert!(!db
            .update_item(&Item {
                id: 999,
                ..item.clone()
            })
            .unwrap());
        assert!(db.delete_item(item.id).unwrap());
        assert!(!db.delete_item(item.id).unwrap());
        assert!(db.item(item.id).unwrap().is_none());
        assert!(db.delete_source(second.id).unwrap());
        assert!(db.delete_source(source.id).unwrap());
        assert!(db.sources().unwrap().is_empty());
    }

    #[test]
    fn constraints_reject_invalid_and_duplicate_rows() {
        let temp = TempDb::new("constraints");
        let db = LibraryDb::open(temp.path()).unwrap();
        assert!(db
            .connection
            .execute("INSERT INTO sources (path) VALUES ('')", [])
            .is_err());
        let source = db.upsert_source(source_input("C:\\Media")).unwrap();
        assert!(db.upsert_source(source_input("C:\\Media")).is_ok());
        assert!(db
            .upsert_item(item_input(999, "missing.mkv", "movie"))
            .is_err());
        let item = db
            .upsert_item(item_input(source.id, "movie.mkv", "movie"))
            .unwrap();
        assert!(db
            .connection
            .execute(
                "INSERT INTO items (source_id, path, kind) VALUES (?1, ?2, 'invalid')",
                params![source.id, "bad.mkv"],
            )
            .is_err());
        assert!(db
            .connection
            .execute(
                "INSERT INTO items (source_id, path, kind) VALUES (?1, ?2, 'movie')",
                params![source.id, "movie.mkv"],
            )
            .is_err());
        assert!(db
            .connection
            .execute(
                "INSERT INTO movies (item_id, title, year) VALUES (?1, 'Bad', -1)",
                params![item.id],
            )
            .is_err());
        assert!(db
            .connection
            .execute(
                "INSERT INTO movies (item_id, title, runtime_seconds) VALUES (?1, 'Bad', -1)",
                params![item.id],
            )
            .is_err());
        assert!(db
            .connection
            .execute(
                "INSERT INTO provider_ids (item_id, provider, provider_id) VALUES (?1, '', '1')",
                params![item.id],
            )
            .is_err());
        assert!(db
            .connection
            .execute(
                "INSERT INTO watch_state (item_id, position_seconds) VALUES (?1, -1.0)",
                params![item.id],
            )
            .is_err());
    }

    #[test]
    fn metadata_hierarchy_enforces_foreign_keys_and_numbering() {
        let temp = TempDb::new("hierarchy");
        let db = LibraryDb::open(temp.path()).unwrap();
        let source = db.upsert_source(source_input("C:\\TV")).unwrap();
        let series_item = db
            .upsert_item(item_input(source.id, "show", "series"))
            .unwrap();
        db.connection
            .execute(
                "INSERT INTO series (item_id, title) VALUES (?1, 'Show')",
                params![series_item.id],
            )
            .unwrap();
        assert!(db
            .connection
            .execute(
                "INSERT INTO series (item_id, title) VALUES (?1, 'Show again')",
                params![series_item.id],
            )
            .is_err());
        db.connection
            .execute(
                "INSERT INTO seasons (series_id, number) VALUES (?1, 1)",
                params![series_item.id],
            )
            .unwrap();
        let season_id: i64 = db
            .connection
            .query_row(
                "SELECT id FROM seasons WHERE series_id = ?1 AND number = 1",
                params![series_item.id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(db
            .connection
            .execute(
                "INSERT INTO seasons (series_id, number) VALUES (?1, 1)",
                params![series_item.id],
            )
            .is_err());

        let episode_item = db
            .upsert_item(item_input(source.id, "s01e01.mkv", "episode"))
            .unwrap();
        db.connection
            .execute(
                "INSERT INTO episodes (item_id, season_id, number) VALUES (?1, ?2, 1)",
                params![episode_item.id, season_id],
            )
            .unwrap();
        assert!(db
            .connection
            .execute(
                "INSERT INTO episodes (item_id, season_id, number) VALUES (?1, ?2, 1)",
                params![episode_item.id, season_id],
            )
            .is_err());
        assert!(db
            .connection
            .execute(
                "INSERT INTO episodes (item_id, season_id, number) VALUES (?1, 999, 2)",
                params![episode_item.id],
            )
            .is_err());
        assert!(db
            .connection
            .execute(
                "INSERT INTO artwork (item_id, kind, path) VALUES (?1, 'invalid', 'art.jpg')",
                params![episode_item.id],
            )
            .is_err());
    }

    #[test]
    fn deleting_a_source_cascades_to_items_and_metadata() {
        let temp = TempDb::new("cascade");
        let db = LibraryDb::open(temp.path()).unwrap();
        let source = db.upsert_source(source_input("C:\\Media")).unwrap();
        let item = db
            .upsert_item(item_input(source.id, "movie.mkv", "movie"))
            .unwrap();
        db.connection
            .execute_batch(&format!(
                "INSERT INTO movies (item_id, title) VALUES ({}, 'Movie');
                 INSERT INTO artwork (item_id, kind, path) VALUES ({}, 'poster', 'poster.jpg');
                 INSERT INTO provider_ids (item_id, provider, provider_id) VALUES ({}, 'tmdb', '42');
                 INSERT INTO manual_matches (item_id, provider, provider_id) VALUES ({}, 'tmdb', '42');
                 INSERT INTO watch_state (item_id, position_seconds) VALUES ({}, 12.0);",
                item.id, item.id, item.id, item.id, item.id
            ))
            .unwrap();

        assert!(db.delete_source(source.id).unwrap());
        for table in [
            "sources",
            "items",
            "movies",
            "artwork",
            "provider_ids",
            "provider_metadata",
            "manual_matches",
            "watch_state",
        ] {
            assert_eq!(table_count(&db.connection, table), 0, "{table}");
        }
    }

    #[test]
    fn watch_state_round_trips_and_invalid_updates_leave_it_unchanged() {
        let temp = TempDb::new("watch");
        let db = LibraryDb::open(temp.path()).unwrap();
        let source = db.upsert_source(source_input("C:\\Media")).unwrap();
        let item = db
            .upsert_item(item_input(source.id, "movie.mkv", "movie"))
            .unwrap();
        assert_eq!(db.load_watch_state(item.id).unwrap(), None);

        let state = WatchState {
            position_seconds: 123.5,
            duration_seconds: Some(240.0),
            playback_speed: 1.5,
            completed: false,
            last_played_at: 1_700_000_000,
        };
        db.save_watch_state(item.id, &state).unwrap();
        assert_eq!(db.load_watch_state(item.id).unwrap(), Some(state.clone()));

        for invalid in [
            WatchState {
                position_seconds: f64::NAN,
                ..state.clone()
            },
            WatchState {
                position_seconds: f64::INFINITY,
                ..state.clone()
            },
            WatchState {
                position_seconds: -1.0,
                ..state.clone()
            },
            WatchState {
                duration_seconds: Some(-1.0),
                ..state.clone()
            },
            WatchState {
                playback_speed: 0.0,
                ..state.clone()
            },
            WatchState {
                last_played_at: -1,
                ..state.clone()
            },
        ] {
            assert!(matches!(
                db.save_watch_state(item.id, &invalid),
                Err(Error::Invalid(_))
            ));
            assert_eq!(db.load_watch_state(item.id).unwrap(), Some(state.clone()));
        }

        let completed = WatchState {
            position_seconds: 0.0,
            duration_seconds: None,
            playback_speed: 1.0,
            completed: true,
            last_played_at: 1_700_000_100,
        };
        db.save_watch_state(item.id, &completed).unwrap();
        assert_eq!(db.load_watch_state(item.id).unwrap(), Some(completed));
    }

    fn snapshot(
        kind: &str,
        provider: &str,
        provider_id: &str,
        title: &str,
        fetched_at: i64,
        revision: i64,
    ) -> ProviderMetadata {
        ProviderMetadata {
            kind: kind.into(),
            provider: provider.into(),
            provider_id: provider_id.into(),
            title: Some(title.into()),
            year: Some(1999),
            overview: Some("Provider overview".into()),
            rating: Some(8.5),
            runtime_seconds: Some(8160),
            genres: vec!["Action".into(), "Sci-Fi".into()],
            poster_path: Some("/poster.jpg".into()),
            backdrop_path: Some("/backdrop.jpg".into()),
            fetched_at,
            revision,
        }
    }

    fn manual_match(provider: &str, provider_id: &str) -> ManualMatch {
        ManualMatch {
            kind: "movie".into(),
            provider: provider.into(),
            provider_id: provider_id.into(),
            confidence: 95,
            revision: 1,
        }
    }

    #[test]
    fn migration_from_v2_preserves_rows_and_adds_enrichment_schema() {
        let temp = TempDb::new("v2-upgrade");
        let (source_id, item_id) = {
            let connection = Connection::open(temp.path()).unwrap();
            connection.execute_batch(SCHEMA_V1).unwrap();
            connection.execute_batch(SCHEMA_V2).unwrap();
            connection
                .pragma_update(None, "user_version", 2_i64)
                .unwrap();
            let source_id: i64 = connection
                .query_row(
                    "INSERT INTO sources (path, name) VALUES ('C:\\Media', 'Media') RETURNING id",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let item_id: i64 = connection
                .query_row(
                    "INSERT INTO items (source_id, path, kind, title)
                     VALUES (?1, 'movie.mkv', 'movie', 'Movie') RETURNING id",
                    params![source_id],
                    |row| row.get(0),
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO watch_state (item_id, position_seconds, completed, last_played_at)
                     VALUES (?1, 42.0, 1, 1700000000)",
                    params![item_id],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO manual_matches (item_id, provider, provider_id)
                     VALUES (?1, 'tmdb', '603')",
                    params![item_id],
                )
                .unwrap();
            (source_id, item_id)
        };

        let db = LibraryDb::open(temp.path()).unwrap();
        let version: i64 = db
            .connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(db.source(source_id).unwrap().unwrap().path, "C:\\Media");
        assert_eq!(
            db.item(item_id).unwrap().unwrap().title.as_deref(),
            Some("Movie")
        );
        let watch = db.load_watch_state(item_id).unwrap().unwrap();
        assert_eq!(watch.position_seconds, 42.0);
        assert!(watch.completed);

        let matched = db.load_manual_match(item_id).unwrap().unwrap();
        assert_eq!(matched.provider, "tmdb");
        assert_eq!(matched.provider_id, "603");
        assert_eq!(matched.kind, "movie");
        assert_eq!(matched.confidence, 100);
        assert_eq!(matched.revision, 1);

        let stored = snapshot("movie", "tmdb", "603", "The Matrix", 100, 1);
        db.save_provider_metadata(item_id, &stored).unwrap();
        assert_eq!(
            db.load_provider_metadata(item_id, "tmdb", "603").unwrap(),
            Some(stored)
        );
    }

    #[test]
    fn provider_metadata_round_trips_updates_and_rejects_unsafe_text() {
        let temp = TempDb::new("enrichment");
        let db = LibraryDb::open(temp.path()).unwrap();
        let source = db.upsert_source(source_input("C:\\Media")).unwrap();
        let item = db
            .upsert_item(item_input(source.id, "movie.mkv", "movie"))
            .unwrap();

        let matrix = snapshot("movie", "tmdb", "603", "The Matrix", 100, 1);
        assert_eq!(
            db.load_provider_metadata(item.id, "tmdb", "603").unwrap(),
            None
        );
        db.save_provider_metadata(item.id, &matrix).unwrap();
        assert_eq!(
            db.load_provider_metadata(item.id, "tmdb", "603").unwrap(),
            Some(matrix.clone())
        );
        assert_eq!(
            db.active_provider_metadata(item.id).unwrap(),
            Some(matrix.clone())
        );

        let revised = ProviderMetadata {
            title: Some("The Matrix (remastered)".into()),
            revision: 2,
            fetched_at: 200,
            ..matrix.clone()
        };
        db.save_provider_metadata(item.id, &revised).unwrap();
        assert_eq!(
            db.load_provider_metadata(item.id, "tmdb", "603").unwrap(),
            Some(revised.clone())
        );
        assert_eq!(table_count(&db.connection, "provider_metadata"), 1);

        let other = snapshot("movie", "tvdb", "42", "Matrix", 300, 1);
        db.save_provider_metadata(item.id, &other).unwrap();
        assert_eq!(table_count(&db.connection, "provider_metadata"), 2);
        assert_eq!(
            db.load_provider_metadata(item.id, "tmdb", "603").unwrap(),
            Some(revised.clone())
        );
        assert_eq!(db.active_provider_metadata(item.id).unwrap(), Some(other));

        for invalid in [
            ProviderMetadata {
                provider_id: String::new(),
                ..matrix.clone()
            },
            ProviderMetadata {
                provider_id: "https://api.example/3?api_key=SECRET".into(),
                ..matrix.clone()
            },
            ProviderMetadata {
                kind: "unknown".into(),
                ..matrix.clone()
            },
            ProviderMetadata {
                poster_path: Some("https://cdn.example/p.jpg?token=SECRET".into()),
                ..matrix.clone()
            },
            ProviderMetadata {
                title: Some("x".repeat(MAX_TEXT_BYTES + 1)),
                ..matrix.clone()
            },
            ProviderMetadata {
                year: Some(-1),
                ..matrix.clone()
            },
            ProviderMetadata {
                rating: Some(11.0),
                ..matrix.clone()
            },
            ProviderMetadata {
                revision: 0,
                ..matrix.clone()
            },
        ] {
            assert!(matches!(
                db.save_provider_metadata(item.id, &invalid),
                Err(Error::Invalid(_))
            ));
        }
        assert_eq!(
            db.load_provider_metadata(item.id, "tmdb", "603").unwrap(),
            Some(revised)
        );
        assert_eq!(table_count(&db.connection, "provider_metadata"), 2);
    }

    #[test]
    fn manual_match_takes_precedence_and_survives_item_updates() {
        let temp = TempDb::new("precedence");
        let db = LibraryDb::open(temp.path()).unwrap();
        let source = db.upsert_source(source_input("C:\\Media")).unwrap();
        let item = db
            .upsert_item(item_input(source.id, "movie.mkv", "movie"))
            .unwrap();

        let tmdb = snapshot("movie", "tmdb", "603", "The Matrix", 100, 1);
        let tvdb = snapshot("series", "tvdb", "42", "Matrix", 200, 1);
        db.save_provider_metadata(item.id, &tmdb).unwrap();
        db.save_provider_metadata(item.id, &tvdb).unwrap();
        assert_eq!(db.active_provider_metadata(item.id).unwrap(), Some(tvdb));

        let chosen = manual_match("tmdb", "603");
        db.save_manual_match(item.id, &chosen).unwrap();
        assert_eq!(db.load_manual_match(item.id).unwrap(), Some(chosen.clone()));
        assert_eq!(
            db.active_provider_metadata(item.id).unwrap(),
            Some(tmdb.clone())
        );

        let mut renamed = item.clone();
        renamed.title = Some("Renamed".into());
        assert!(db.update_item(&renamed).unwrap());
        assert_eq!(db.load_manual_match(item.id).unwrap(), Some(chosen.clone()));
        assert_eq!(
            db.active_provider_metadata(item.id).unwrap(),
            Some(tmdb.clone())
        );

        let refreshed = snapshot("series", "tvdb", "42", "Matrix", 400, 2);
        db.save_provider_metadata(item.id, &refreshed).unwrap();
        assert_eq!(
            db.active_provider_metadata(item.id).unwrap(),
            Some(tmdb.clone())
        );

        let missing = manual_match("tmdb", "999");
        db.save_manual_match(item.id, &missing).unwrap();
        assert_eq!(db.load_manual_match(item.id).unwrap(), Some(missing));
        assert_eq!(db.active_provider_metadata(item.id).unwrap(), None);

        assert!(db.clear_manual_match(item.id).unwrap());
        assert_eq!(db.load_manual_match(item.id).unwrap(), None);
        assert_eq!(
            db.active_provider_metadata(item.id).unwrap(),
            Some(refreshed)
        );
        assert!(!db.clear_manual_match(item.id).unwrap());

        for invalid in [
            ManualMatch {
                kind: "bogus".into(),
                ..chosen.clone()
            },
            ManualMatch {
                provider: String::new(),
                ..chosen.clone()
            },
            ManualMatch {
                provider_id: String::new(),
                ..chosen.clone()
            },
            ManualMatch {
                confidence: 101,
                ..chosen.clone()
            },
            ManualMatch {
                revision: 0,
                ..chosen
            },
        ] {
            assert!(matches!(
                db.save_manual_match(item.id, &invalid),
                Err(Error::Invalid(_))
            ));
        }
    }

    #[test]
    fn deleting_an_item_cascades_to_enrichment_rows() {
        let temp = TempDb::new("enrichment-cascade");
        let db = LibraryDb::open(temp.path()).unwrap();
        let source = db.upsert_source(source_input("C:\\Media")).unwrap();
        let item = db
            .upsert_item(item_input(source.id, "movie.mkv", "movie"))
            .unwrap();
        db.save_provider_metadata(item.id, &snapshot("movie", "tmdb", "603", "M", 100, 1))
            .unwrap();
        db.save_manual_match(item.id, &manual_match("tmdb", "603"))
            .unwrap();

        assert!(db.delete_item(item.id).unwrap());
        assert_eq!(table_count(&db.connection, "provider_metadata"), 0);
        assert_eq!(table_count(&db.connection, "manual_matches"), 0);
        assert_eq!(db.load_manual_match(item.id).unwrap(), None);
        assert_eq!(
            db.load_provider_metadata(item.id, "tmdb", "603").unwrap(),
            None
        );
    }

    #[test]
    fn future_schema_version_is_rejected() {
        let temp = TempDb::new("future-version");
        let db = LibraryDb::open(temp.path()).unwrap();
        drop(db);
        let connection = Connection::open(temp.path()).unwrap();
        connection
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(connection);

        let error = LibraryDb::open(temp.path()).unwrap_err();
        assert!(matches!(error, Error::Invalid(_)));
        assert!(error.to_string().contains("newer"));
    }

    #[test]
    fn corrupt_enrichment_rows_are_rejected_or_bounded() {
        let temp = TempDb::new("corrupt-enrichment");
        let db = LibraryDb::open(temp.path()).unwrap();
        let source = db.upsert_source(source_input("C:\\Media")).unwrap();
        let item = db
            .upsert_item(item_input(source.id, "movie.mkv", "movie"))
            .unwrap();
        let item_id = item.id;
        drop(db);

        let connection = Connection::open(temp.path()).unwrap();
        connection
            .pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        connection
            .execute(
                "INSERT INTO provider_metadata
                     (item_id, kind, provider, provider_id, genres, fetched_at, revision)
                 VALUES (?1, 'movie', 'tmdb', '1', 'not-json', 100, 1)",
                params![item_id],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO provider_metadata
                     (item_id, kind, provider, provider_id, genres, fetched_at, revision)
                 VALUES (?1, 'bogus', 'tvdb', '2', '[]', 100, 1)",
                params![item_id],
            )
            .unwrap();
        let huge = "x".repeat(MAX_TEXT_BYTES + 64);
        connection
            .execute(
                "INSERT INTO provider_metadata
                     (item_id, kind, provider, provider_id, overview, genres, fetched_at, revision)
                 VALUES (?1, 'movie', 'imdb', '3', ?2, '[]', 100, 1)",
                params![item_id, huge],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO manual_matches (item_id, provider, provider_id, kind, confidence, revision)
                 VALUES (?1, 'tmdb', '1', 'movie', 200, 1)",
                params![item_id],
            )
            .unwrap();
        drop(connection);

        let db = LibraryDb::open(temp.path()).unwrap();
        assert!(db.load_provider_metadata(item_id, "tmdb", "1").is_err());
        assert!(db.load_provider_metadata(item_id, "tvdb", "2").is_err());
        let bounded = db
            .load_provider_metadata(item_id, "imdb", "3")
            .unwrap()
            .unwrap();
        assert!(bounded.overview.unwrap().len() <= MAX_TEXT_BYTES);
        assert!(db.load_manual_match(item_id).is_err());
    }

    #[test]
    fn migration_from_v3_preserves_rows_and_adds_collection_tables() {
        let temp = TempDb::new("v3-upgrade");
        let (source_id, item_id) = {
            let connection = Connection::open(temp.path()).unwrap();
            connection.execute_batch(SCHEMA_V1).unwrap();
            connection.execute_batch(SCHEMA_V2).unwrap();
            connection.execute_batch(SCHEMA_V3).unwrap();
            connection
                .pragma_update(None, "user_version", 3_i64)
                .unwrap();
            let source_id: i64 = connection
                .query_row(
                    "INSERT INTO sources (path, name) VALUES ('C:\\Media', 'Media') RETURNING id",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let item_id: i64 = connection
                .query_row(
                    "INSERT INTO items (source_id, path, kind, title)
                     VALUES (?1, 'movie.mkv', 'movie', 'Movie') RETURNING id",
                    params![source_id],
                    |row| row.get(0),
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO watch_state (item_id, position_seconds, completed, last_played_at)
                     VALUES (?1, 42.0, 1, 1700000000)",
                    params![item_id],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO manual_matches (item_id, provider, provider_id)
                     VALUES (?1, 'tmdb', '603')",
                    params![item_id],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO provider_metadata
                         (item_id, kind, provider, provider_id, genres, fetched_at, revision)
                     VALUES (?1, 'movie', 'tmdb', '603', '[]', 100, 1)",
                    params![item_id],
                )
                .unwrap();
            (source_id, item_id)
        };

        let db = LibraryDb::open(temp.path()).unwrap();
        let version: i64 = db
            .connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(db.source(source_id).unwrap().unwrap().path, "C:\\Media");
        assert_eq!(
            db.item(item_id).unwrap().unwrap().title.as_deref(),
            Some("Movie")
        );
        let watch = db.load_watch_state(item_id).unwrap().unwrap();
        assert_eq!(watch.position_seconds, 42.0);
        assert!(watch.completed);
        assert_eq!(
            db.load_manual_match(item_id).unwrap().unwrap().provider_id,
            "603"
        );
        assert!(db
            .load_provider_metadata(item_id, "tmdb", "603")
            .unwrap()
            .is_some());
        assert!(db.collections().unwrap().is_empty());
        assert!(db.smart_playlists().unwrap().is_empty());
    }

    #[test]
    fn collection_crud_updates_and_rejects_invalid_text() {
        let temp = TempDb::new("collection-crud");
        let db = LibraryDb::open(temp.path()).unwrap();
        let first = db
            .create_collection(CollectionInput {
                name: "Favorites".into(),
                description: "Nice".into(),
                color: "#ff0000".into(),
                sort_order: 2,
            })
            .unwrap();
        let second = db
            .create_collection(CollectionInput {
                name: "Watchlist".into(),
                description: String::new(),
                color: String::new(),
                sort_order: 1,
            })
            .unwrap();
        assert!(first.created_at >= 0);
        assert_eq!(
            db.collections().unwrap(),
            vec![second.clone(), first.clone()]
        );
        assert_eq!(db.collection(first.id).unwrap(), Some(first.clone()));

        let mut changed = first.clone();
        changed.name = "Top picks".into();
        changed.description = "Updated".into();
        changed.color = "blue".into();
        changed.sort_order = 0;
        assert!(db.update_collection(&changed).unwrap());
        assert_eq!(db.collection(first.id).unwrap(), Some(changed.clone()));
        assert!(!db
            .update_collection(&Collection {
                id: 999,
                ..changed.clone()
            })
            .unwrap());

        for input in [
            CollectionInput {
                name: "top picks".into(),
                description: String::new(),
                color: String::new(),
                sort_order: 0,
            },
            CollectionInput {
                name: String::new(),
                description: String::new(),
                color: String::new(),
                sort_order: 0,
            },
            CollectionInput {
                name: "x".repeat(MAX_COLLECTION_NAME_BYTES + 1),
                description: String::new(),
                color: String::new(),
                sort_order: 0,
            },
            CollectionInput {
                name: "Long".into(),
                description: "token=SECRET".into(),
                color: String::new(),
                sort_order: 0,
            },
            CollectionInput {
                name: "Bad".into(),
                description: String::new(),
                color: "https://example/key".into(),
                sort_order: 0,
            },
        ] {
            assert!(db.create_collection(input).is_err());
        }

        assert!(db.delete_collection(changed.id).unwrap());
        assert!(!db.delete_collection(changed.id).unwrap());
        assert!(db.collection(changed.id).unwrap().is_none());
        assert_eq!(db.collections().unwrap(), vec![second]);
    }

    #[test]
    fn collection_membership_dedupes_and_reorders_transactionally() {
        let temp = TempDb::new("collection-members");
        let db = LibraryDb::open(temp.path()).unwrap();
        let source = db.upsert_source(source_input("C:\\Media")).unwrap();
        let a = db
            .upsert_item(item_input(source.id, "a.mkv", "movie"))
            .unwrap();
        let b = db
            .upsert_item(item_input(source.id, "b.mkv", "movie"))
            .unwrap();
        let c = db
            .upsert_item(item_input(source.id, "c.mkv", "movie"))
            .unwrap();
        let collection = db
            .create_collection(CollectionInput {
                name: "Ordered".into(),
                description: String::new(),
                color: String::new(),
                sort_order: 0,
            })
            .unwrap();

        assert!(db.add_collection_item(collection.id, a.id).unwrap());
        assert!(!db.add_collection_item(collection.id, a.id).unwrap());
        assert!(db.add_collection_item(collection.id, 999).is_err());
        assert!(db.add_collection_item(collection.id, b.id).unwrap());
        assert!(db.add_collection_item(collection.id, c.id).unwrap());
        let loaded = db.collection_with_items(collection.id).unwrap().unwrap();
        assert_eq!(loaded.collection, collection);
        assert_eq!(loaded.item_ids, vec![a.id, b.id, c.id]);

        db.reorder_collection_items(collection.id, &[c.id, a.id, b.id])
            .unwrap();
        for invalid in [
            vec![a.id, a.id, b.id],
            vec![a.id, b.id],
            vec![a.id, b.id, 999],
        ] {
            assert!(db
                .reorder_collection_items(collection.id, &invalid)
                .is_err());
        }
        assert_eq!(
            db.collection_with_items(collection.id)
                .unwrap()
                .unwrap()
                .item_ids,
            vec![c.id, a.id, b.id]
        );

        assert!(db.remove_collection_item(collection.id, a.id).unwrap());
        assert!(!db.remove_collection_item(collection.id, a.id).unwrap());
        assert!(!db.remove_collection_item(999, c.id).unwrap());
        assert_eq!(
            db.collection_with_items(collection.id)
                .unwrap()
                .unwrap()
                .item_ids,
            vec![c.id, b.id]
        );
        assert!(db.add_collection_item(collection.id, a.id).unwrap());
        assert_eq!(
            db.collection_with_items(collection.id)
                .unwrap()
                .unwrap()
                .item_ids,
            vec![c.id, b.id, a.id]
        );
        assert!(db.collection_with_items(999).unwrap().is_none());
    }

    #[test]
    fn deleting_items_and_collections_cascades_membership_only() {
        let temp = TempDb::new("collection-cascade");
        let db = LibraryDb::open(temp.path()).unwrap();
        let source = db.upsert_source(source_input("C:\\Media")).unwrap();
        let one = db
            .upsert_item(item_input(source.id, "one.mkv", "movie"))
            .unwrap();
        let two = db
            .upsert_item(item_input(source.id, "two.mkv", "movie"))
            .unwrap();
        let first = db
            .create_collection(CollectionInput {
                name: "First".into(),
                description: String::new(),
                color: String::new(),
                sort_order: 0,
            })
            .unwrap();
        let second = db
            .create_collection(CollectionInput {
                name: "Second".into(),
                description: String::new(),
                color: String::new(),
                sort_order: 1,
            })
            .unwrap();
        for collection in [&first, &second] {
            assert!(db.add_collection_item(collection.id, one.id).unwrap());
        }
        assert!(db.add_collection_item(first.id, two.id).unwrap());

        assert!(db.delete_item(one.id).unwrap());
        assert_eq!(
            db.collection_with_items(first.id)
                .unwrap()
                .unwrap()
                .item_ids,
            vec![two.id]
        );
        assert!(db
            .collection_with_items(second.id)
            .unwrap()
            .unwrap()
            .item_ids
            .is_empty());
        assert_eq!(table_count(&db.connection, "collection_items"), 1);

        assert!(db.delete_collection(first.id).unwrap());
        assert_eq!(table_count(&db.connection, "collection_items"), 0);
        assert!(db.item(two.id).unwrap().is_some());
        assert!(db.collection(second.id).unwrap().is_some());
    }

    fn playlist_definition(name: &str, limit: usize) -> String {
        use crate::smart_playlists::{export_json, Field, Operator, Rule, SmartPlaylist};
        let mut definition = SmartPlaylist::new(name);
        definition.limit = limit;
        definition.rules = vec![Rule::new(Field::Title, Operator::Contains, "arr")];
        export_json(&definition).unwrap()
    }

    #[test]
    fn smart_playlists_round_trip_and_reject_invalid_definitions() {
        let temp = TempDb::new("smart-playlists");
        let db = LibraryDb::open(temp.path()).unwrap();
        let definition = playlist_definition("Recent", 25);
        let saved = db
            .save_smart_playlist(SmartPlaylistInput {
                name: "Recent".into(),
                definition: definition.clone(),
                sort_order: 3,
            })
            .unwrap();
        assert_eq!(saved.name, "Recent");
        assert_eq!(saved.definition, definition);
        assert!(saved.created_at >= 0);
        assert_eq!(db.smart_playlist(saved.id).unwrap(), Some(saved.clone()));
        assert_eq!(db.smart_playlists().unwrap(), vec![saved.clone()]);

        let revised = playlist_definition("Revised", 10);
        let updated = db
            .save_smart_playlist(SmartPlaylistInput {
                name: "recent".into(),
                definition: revised.clone(),
                sort_order: 4,
            })
            .unwrap();
        assert_eq!(updated.id, saved.id);
        assert_eq!(updated.created_at, saved.created_at);
        assert_eq!(updated.sort_order, 4);
        assert_eq!(db.smart_playlists().unwrap(), vec![updated.clone()]);

        let mut wrong_version: serde_json::Value = serde_json::from_str(&definition).unwrap();
        wrong_version["version"] = serde_json::json!(2);
        let mut bad_rule: serde_json::Value = serde_json::from_str(&definition).unwrap();
        bad_rule["rules"][0]["operator"] = serde_json::json!("gt");
        for (name, definition) in [
            ("Broken", "{not json".to_owned()),
            ("Future", wrong_version.to_string()),
            ("Bad rule", bad_rule.to_string()),
            ("Huge", "x".repeat(MAX_PLAYLIST_DEFINITION_BYTES + 1)),
            ("token=SECRET", definition.clone()),
            ("", definition.clone()),
        ] {
            assert!(matches!(
                db.save_smart_playlist(SmartPlaylistInput {
                    name: name.into(),
                    definition,
                    sort_order: 0
                }),
                Err(Error::Invalid(_))
            ));
        }
        assert_eq!(db.smart_playlists().unwrap(), vec![updated.clone()]);

        assert!(db.delete_smart_playlist(updated.id).unwrap());
        assert!(!db.delete_smart_playlist(updated.id).unwrap());
        assert!(db.smart_playlist(updated.id).unwrap().is_none());
        assert!(db.smart_playlists().unwrap().is_empty());

        drop(db);
        let connection = Connection::open(temp.path()).unwrap();
        connection
            .pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        let corrupt_id: i64 = connection
            .query_row(
                "INSERT INTO smart_playlists (name, definition) VALUES ('Corrupt', 'not json')
                 RETURNING id",
                [],
                |row| row.get(0),
            )
            .unwrap();
        drop(connection);
        let db = LibraryDb::open(temp.path()).unwrap();
        assert!(db.smart_playlist(corrupt_id).is_err());
        assert!(db.smart_playlists().is_err());
    }
}

//! Local-first SQLite storage for library metadata and playback progress.
//!
//! The DTOs here are deliberately small until the library foundation defines
//! its item model. Timestamps stored by the schema are Unix seconds.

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

pub(crate) const SCHEMA_VERSION: i64 = 3;
pub(crate) const MIGRATIONS: &[&str] = &[SCHEMA_V1, SCHEMA_V2, SCHEMA_V3];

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
                "episodes",
                "items",
                "manual_matches",
                "movies",
                "provider_ids",
                "provider_metadata",
                "seasons",
                "series",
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
}

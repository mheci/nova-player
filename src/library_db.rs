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

pub(crate) const SCHEMA_VERSION: i64 = 2;
pub(crate) const MIGRATIONS: &[&str] = &[SCHEMA_V1, SCHEMA_V2];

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
}

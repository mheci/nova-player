//! Production [`WatchStore`] over the local library database.
//!
//! [`crate::watch_db_sync`] owns the policy — throttling, monotonic positions
//! and the Settings merge. This adapter only maps it to SQLite: resolve a
//! playback path or Settings key against indexed item paths, read stored values
//! with bounds, and commit each batch in one transaction. No GPUI, no clock and
//! no file IO beyond the connection supplied by the caller.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::params;

use crate::library_db::{LibraryDb, WatchState};
use crate::player::path_key;
use crate::watch_db_sync::WatchStore;

/// Matches `library_db::MAX_PATH_BYTES`; reads fetch one extra byte so an
/// oversized stored path is rejected instead of being truncated into a valid
/// one. Numeric watch columns are bounded by SQLite's own types.
const MAX_PATH_BYTES: usize = 1024;
const BOUNDED_PATH: &str = "substr(path, 1, 1025)";

/// `WatchStore` backed by the library schema. `rusqlite::Connection` is `Send`
/// but not `Sync`, so the shared connection is mutex-guarded; poison is ignored
/// because a panic elsewhere must not make progress writes unavailable.
pub struct LibraryDbWatchStore {
    db: Arc<Mutex<LibraryDb>>,
}

impl LibraryDbWatchStore {
    pub fn new(db: Arc<Mutex<LibraryDb>>) -> Self {
        Self { db }
    }

    fn lock(&self) -> MutexGuard<'_, LibraryDb> {
        self.db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl WatchStore for LibraryDbWatchStore {
    fn load(&self, item_id: i64) -> Result<Option<WatchState>, String> {
        self.lock()
            .load_watch_state(item_id)
            .map_err(|error| error.to_string())
    }

    fn all(&self) -> Result<Vec<(i64, WatchState)>, String> {
        let db = self.lock();
        let mut statement = db
            .connection()
            .prepare(
                "SELECT item_id, position_seconds, duration_seconds, playback_speed, \
                        completed, last_played_at
                 FROM watch_state ORDER BY item_id",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    WatchState {
                        position_seconds: row.get(1)?,
                        duration_seconds: row.get(2)?,
                        playback_speed: row.get(3)?,
                        completed: row.get(4)?,
                        last_played_at: row.get(5)?,
                    },
                ))
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())
    }

    /// Local item paths are indexed verbatim; compare through `path_key` so
    /// case and separator differences between playback and the scan resolve to
    /// the same item. Redacted network Settings keys match no local item.
    fn resolve_path(&self, path: &str) -> Result<Option<i64>, String> {
        let key = path_key(Path::new(path));
        let db = self.lock();
        let sql = format!("SELECT id, {BOUNDED_PATH} FROM items ORDER BY id");
        let mut statement = db
            .connection()
            .prepare(&sql)
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            let (id, stored) = row.map_err(|error| error.to_string())?;
            // A corrupt oversized row cannot be a valid match, and must not
            // stop other paths from resolving.
            if stored.len() > MAX_PATH_BYTES {
                continue;
            }
            if path_key(Path::new(&stored)) == key {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    fn path_for_item(&self, item_id: i64) -> Option<String> {
        let db = self.lock();
        let sql = format!("SELECT {BOUNDED_PATH} FROM items WHERE id = ?1");
        let path: String = db
            .connection()
            .query_row(&sql, params![item_id], |row| row.get(0))
            .ok()?;
        (path.len() <= MAX_PATH_BYTES).then_some(path)
    }

    /// An unknown item is not "missing": only an explicit scan flag blocks
    /// creating a row, matching the synchronizer's upsert policy.
    fn is_missing(&self, item_id: i64) -> Result<bool, String> {
        let missing = self
            .lock()
            .is_item_missing(item_id)
            .map_err(|error| error.to_string())?;
        Ok(missing.unwrap_or(false))
    }

    fn save_batch(&self, rows: &[(i64, WatchState)]) -> Result<(), String> {
        let db = self.lock();
        // Writes through the connection while the transaction is open are part
        // of it: a bad row rolls back every row, so a failed batch can be
        // retried whole without leaving a partial write behind.
        let transaction = db
            .connection()
            .unchecked_transaction()
            .map_err(|error| error.to_string())?;
        for (item_id, state) in rows {
            db.save_watch_state(*item_id, state)
                .map_err(|error| error.to_string())?;
        }
        transaction.commit().map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library_db::{ItemInput, SourceInput};
    use crate::settings::Settings;
    use crate::watch_db_sync::{PlaybackUpdate, SyncConfig, WatchDbSync, WatchItem};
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
                "nova-watch-store-test-{label}-{}-{}",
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

    fn shared(temp: &TempDb) -> Arc<Mutex<LibraryDb>> {
        Arc::new(Mutex::new(LibraryDb::open(temp.path()).unwrap()))
    }

    fn seed(db: &LibraryDb, path: &str) -> i64 {
        let source = db
            .upsert_source(SourceInput {
                path: "C:\\videos".into(),
                name: None,
                enabled: true,
            })
            .unwrap();
        db.upsert_item(ItemInput {
            source_id: source.id,
            path: path.into(),
            kind: "movie".into(),
            title: None,
        })
        .unwrap()
        .id
    }

    fn state(position: f64, duration: Option<f64>, at: i64) -> WatchState {
        WatchState {
            position_seconds: position,
            duration_seconds: duration,
            playback_speed: 1.0,
            completed: false,
            last_played_at: at,
        }
    }

    fn update(item: WatchItem, position: f64, now: i64) -> PlaybackUpdate {
        PlaybackUpdate {
            item,
            position,
            duration: 100.0,
            speed: 1.25,
            finished: false,
            now,
        }
    }

    #[test]
    fn save_load_roundtrip_and_all() {
        let temp = TempDb::new("roundtrip");
        let db = LibraryDb::open(temp.path()).unwrap();
        let id = seed(&db, "C:\\videos\\one.mkv");
        let store = LibraryDbWatchStore::new(Arc::new(Mutex::new(db)));
        let row = WatchState {
            position_seconds: 42.5,
            duration_seconds: Some(120.0),
            playback_speed: 1.25,
            completed: false,
            last_played_at: 1_000,
        };

        assert_eq!(store.load(id).unwrap(), None);
        store.save_batch(&[(id, row.clone())]).unwrap();
        assert_eq!(store.load(id).unwrap(), Some(row.clone()));
        assert_eq!(store.all().unwrap(), vec![(id, row)]);
    }

    #[test]
    fn a_failed_batch_writes_nothing() {
        let temp = TempDb::new("atomic");
        let db = LibraryDb::open(temp.path()).unwrap();
        let id = seed(&db, "C:\\videos\\one.mkv");
        let store = LibraryDbWatchStore::new(Arc::new(Mutex::new(db)));
        let valid = state(10.0, Some(100.0), 100);

        // Validation failure on the second row rolls the first one back.
        let invalid = WatchState {
            position_seconds: -1.0,
            ..valid.clone()
        };
        assert!(store
            .save_batch(&[(id, valid.clone()), (id, invalid)])
            .is_err());
        assert_eq!(store.load(id).unwrap(), None);

        // A constraint failure (unknown item) rolls back likewise.
        assert!(store
            .save_batch(&[(id, valid.clone()), (i64::MAX, valid)])
            .is_err());
        assert_eq!(store.load(id).unwrap(), None);
    }

    #[test]
    fn resolves_paths_by_key_and_bounds_stored_paths() {
        let temp = TempDb::new("paths");
        let db = LibraryDb::open(temp.path()).unwrap();
        let id = seed(&db, "C:\\Videos\\Movie.mkv");
        let source_id = db.sources().unwrap()[0].id;
        let oversized = "x".repeat(MAX_PATH_BYTES + 1);
        let big_id = db
            .upsert_item(ItemInput {
                source_id,
                path: oversized.clone(),
                kind: "movie".into(),
                title: None,
            })
            .unwrap()
            .id;
        let store = LibraryDbWatchStore::new(Arc::new(Mutex::new(db)));

        assert_eq!(store.resolve_path("c:/videos/MOVIE.MKV").unwrap(), Some(id));
        assert_eq!(store.resolve_path("C:\\Videos\\Other.mkv").unwrap(), None);
        assert_eq!(
            store.path_for_item(id).as_deref(),
            Some("C:\\Videos\\Movie.mkv")
        );
        assert_eq!(store.path_for_item(i64::MAX), None);

        // Oversized stored paths are rejected, not silently truncated, and do
        // not break lookups for other items.
        assert_eq!(store.resolve_path(&oversized).unwrap(), None);
        assert_eq!(store.path_for_item(big_id), None);
    }

    #[test]
    fn missing_items_are_flagged_and_not_created() {
        let temp = TempDb::new("missing");
        let shared = shared(&temp);
        let present = seed(&shared.lock().unwrap(), "C:\\videos\\present.mkv");
        let missing = seed(&shared.lock().unwrap(), "C:\\videos\\gone.mkv");
        shared
            .lock()
            .unwrap()
            .set_item_missing(missing, true)
            .unwrap();

        let store = LibraryDbWatchStore::new(shared.clone());
        assert!(!store.is_missing(present).unwrap());
        assert!(store.is_missing(missing).unwrap());
        assert!(!store.is_missing(i64::MAX).unwrap());

        let mut sync = WatchDbSync::with_config(
            store,
            SyncConfig {
                allow_upsert: true,
                ..SyncConfig::default()
            },
        );
        sync.observe(update(
            WatchItem::Path("C:\\videos\\gone.mkv".into()),
            30.0,
            1_000,
        ));
        sync.flush().unwrap();
        assert_eq!(
            shared.lock().unwrap().load_watch_state(missing).unwrap(),
            None,
            "missing item stays rowless"
        );

        sync.observe(update(
            WatchItem::Path("C:\\videos\\present.mkv".into()),
            20.0,
            1_000,
        ));
        sync.flush().unwrap();
        assert_eq!(
            shared
                .lock()
                .unwrap()
                .load_watch_state(present)
                .unwrap()
                .unwrap()
                .position_seconds,
            20.0
        );
    }

    #[test]
    fn positions_are_monotonic_and_finished_rows_clear_resume() {
        let temp = TempDb::new("monotonic");
        let shared = shared(&temp);
        let path = "C:\\videos\\movie.mkv";
        let id = seed(&shared.lock().unwrap(), path);
        shared
            .lock()
            .unwrap()
            .save_watch_state(id, &state(0.0, Some(100.0), 0))
            .unwrap();
        let store = LibraryDbWatchStore::new(shared.clone());
        let mut sync = WatchDbSync::new(store);

        sync.observe(update(WatchItem::Path(path.into()), 20.0, 1_000));
        assert_eq!(
            shared
                .lock()
                .unwrap()
                .load_watch_state(id)
                .unwrap()
                .unwrap()
                .position_seconds,
            20.0
        );
        sync.observe(update(WatchItem::Path(path.into()), 5.0, 1_001));
        assert_eq!(
            shared
                .lock()
                .unwrap()
                .load_watch_state(id)
                .unwrap()
                .unwrap()
                .position_seconds,
            20.0,
            "position never regresses"
        );
        sync.flush().unwrap();
        sync.observe(update(WatchItem::Path(path.into()), 30.0, 1_002));

        let mut settings = Settings::default();
        settings.resume_positions.insert(path.into(), 10.0);
        settings.resume_speeds.insert(path.into(), 1.5);
        sync.finish(1_003).unwrap();
        assert!(
            shared
                .lock()
                .unwrap()
                .load_watch_state(id)
                .unwrap()
                .unwrap()
                .completed
        );

        let cleared = sync.apply_to_settings(&mut settings, 0).unwrap();
        assert!(cleared.contains(&path.to_owned()));
        assert!(!settings.resume_positions.contains_key(path));
        assert!(!settings.resume_speeds.contains_key(path));
    }
}

//! UI-free host integration for persisted watch state.
//!
//! Owns a [`WatchDbSync`] and its [`LibraryDbWatchStore`] over one shared
//! [`LibraryDb`] handle. The host supplies the clock and the current item; this
//! module never starts playback, walks the filesystem or touches GPUI. Legacy
//! Settings resume maps are reconciled once at startup (newest wins), and
//! network locations stay out of the database: they resolve to no item row,
//! and only their redacted safe key can reach a report.

use std::error::Error as StdError;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::library_db::{LibraryDb, WatchState};
use crate::playback_session::WATCH_THROTTLE_SECS;
use crate::settings::Settings;
use crate::watch_db_sync::{
    FlushReport, PlaybackUpdate, SettingsImport, SyncConfig, SyncError, WatchDbSync, WatchItem,
};
use crate::watch_store::LibraryDbWatchStore;

/// Identity accepted by [`WatchSyncHost::set_item`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Id(i64),
    Path(String),
}

impl From<i64> for Item {
    fn from(id: i64) -> Self {
        Self::Id(id)
    }
}

impl From<&str> for Item {
    fn from(path: &str) -> Self {
        Self::Path(path.to_owned())
    }
}

impl From<String> for Item {
    fn from(path: String) -> Self {
        Self::Path(path)
    }
}

impl From<&Path> for Item {
    fn from(path: &Path) -> Self {
        Self::Path(path.to_string_lossy().into_owned())
    }
}

impl From<PathBuf> for Item {
    fn from(path: PathBuf) -> Self {
        Self::Path(path.to_string_lossy().into_owned())
    }
}

impl From<WatchItem> for Item {
    fn from(item: WatchItem) -> Self {
        match item {
            WatchItem::Id(id) => Self::Id(id),
            WatchItem::Path(path) => Self::Path(path),
        }
    }
}

impl From<Item> for WatchItem {
    fn from(item: Item) -> Self {
        match item {
            Item::Id(id) => Self::Id(id),
            Item::Path(path) => Self::Path(path),
        }
    }
}

#[derive(Debug)]
pub enum WatchSyncHostError {
    Sync(SyncError),
    Store(String),
}

impl fmt::Display for WatchSyncHostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sync(error) => write!(f, "{error}"),
            Self::Store(message) => write!(f, "watch state reconciliation failed: {message}"),
        }
    }
}

impl StdError for WatchSyncHostError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Sync(error) => Some(error),
            Self::Store(_) => None,
        }
    }
}

impl From<SyncError> for WatchSyncHostError {
    fn from(error: SyncError) -> Self {
        Self::Sync(error)
    }
}

/// What the one-time startup reconciliation did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StartupReport {
    pub imported: SettingsImport,
    pub written: Vec<(i64, WatchState)>,
    /// Resume keys removed while projecting DB rows back into Settings.
    pub cleared_settings: Vec<String>,
}

/// Host-facing watch-state service. Mutating methods are host-thread-only;
/// every DB operation goes through the shared handle's mutex.
pub struct WatchSyncHost {
    db: Arc<Mutex<LibraryDb>>,
    sync: WatchDbSync<LibraryDbWatchStore>,
    current: Option<WatchItem>,
    /// Last tick, replayed at finish so completion always has a pending row.
    last: Option<PlaybackUpdate>,
    last_tick_at: i64,
    startup: StartupReport,
}

impl WatchSyncHost {
    /// Start against the shared library DB, migrating legacy Settings resume
    /// entries into it once and then projecting the merged DB rows back into
    /// Settings. `settings_observed_at` is the caller's clock for the Settings
    /// file (for example its mtime), used for newest-wins conflicts.
    pub fn start(
        db: Arc<Mutex<LibraryDb>>,
        settings: &mut Settings,
        settings_observed_at: i64,
    ) -> Result<Self, WatchSyncHostError> {
        let store = LibraryDbWatchStore::new(Arc::clone(&db));
        // Indexed, present items are safe to upsert; a scan-flagged missing
        // item is still rejected by the store's `is_missing` check.
        let config = SyncConfig {
            allow_upsert: true,
            ..SyncConfig::default()
        };
        let mut sync = WatchDbSync::with_config(store, config);
        let imported = sync
            .import_settings(settings, settings_observed_at)
            .map_err(WatchSyncHostError::Store)?;
        for key in &imported.cleared_settings {
            settings.resume_positions.remove(key);
            settings.resume_speeds.remove(key);
        }
        let flushed = sync.flush()?;
        let cleared_settings = sync
            .apply_to_settings(settings, settings_observed_at)
            .map_err(WatchSyncHostError::Store)?;
        Ok(Self {
            db,
            sync,
            current: None,
            last: None,
            last_tick_at: 0,
            startup: StartupReport {
                imported,
                written: flushed.written,
                cleared_settings,
            },
        })
    }

    /// What the startup reconciliation migrated and cleared.
    pub fn startup_report(&self) -> &StartupReport {
        &self.startup
    }

    /// The shared database handle, for hosts that need to inspect indexed items.
    pub fn db(&self) -> &Arc<Mutex<LibraryDb>> {
        &self.db
    }

    /// Select the playing item. Progress for the previous item is flushed, and
    /// later updates for it are stale. A network location is kept in memory
    /// only; its safe key resolves to no library row.
    pub fn set_item(&mut self, item: impl Into<Item>) {
        let item: WatchItem = item.into().into();
        self.sync.set_item(item.clone());
        self.current = Some(item);
    }

    /// Record a playback tick for the current item. Throttling and coalescing
    /// live in [`WatchDbSync`]; a failed write stays queued for the next flush.
    pub fn observe(&mut self, position: f64, duration: f64, speed: f32, now: i64) {
        let Some(item) = self.current.clone() else {
            return;
        };
        let update = PlaybackUpdate {
            item,
            position,
            duration,
            speed,
            finished: false,
            now,
        };
        self.last = Some(update.clone());
        self.sync.observe(update);
    }

    /// Immediate save on pause/stop, bypassing the tick throttle.
    pub fn pause(&mut self, now: i64) -> Result<FlushReport, WatchSyncHostError> {
        Ok(self.sync.pause(now)?)
    }

    pub fn stop(&mut self, now: i64) -> Result<FlushReport, WatchSyncHostError> {
        Ok(self.sync.stop(now)?)
    }

    /// Mark the current item completed and drop its resume entry from Settings.
    pub fn finish(
        &mut self,
        settings: &mut Settings,
        now: i64,
    ) -> Result<FlushReport, WatchSyncHostError> {
        if let Some(mut update) = self.last.clone() {
            // `finish` marks a *pending* row complete. The last tick may have
            // already flushed, so replay it with a zero clock: that cannot be
            // due, and `finish` stamps the real time on the row it writes.
            update.now = 0;
            self.sync.observe(update);
        }
        let report = self.sync.finish(now)?;
        self.last = None;
        for key in &report.cleared_resume {
            settings.resume_positions.remove(key);
            settings.resume_speeds.remove(key);
        }
        Ok(report)
    }

    /// Periodic host pump. Flushes only when the throttle allows it, so calling
    /// this on every UI frame cannot turn ticks into a DB write storm.
    pub fn tick(&mut self, now: i64) -> Result<FlushReport, WatchSyncHostError> {
        if self.last_tick_at > 0 && now.saturating_sub(self.last_tick_at) < WATCH_THROTTLE_SECS {
            return Ok(FlushReport::default());
        }
        let report = self.sync.flush()?;
        if !report.written.is_empty() {
            self.last_tick_at = now;
        }
        Ok(report)
    }

    /// Write everything pending, including rows queued by an earlier failure.
    pub fn flush(&mut self) -> Result<FlushReport, WatchSyncHostError> {
        Ok(self.sync.flush()?)
    }

    /// Final flush. A failure leaves every row queued for a caller retry.
    pub fn shutdown(&mut self) -> Result<FlushReport, WatchSyncHostError> {
        Ok(self.sync.shutdown()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library_db::{ItemInput, SourceInput};
    use crate::playback_session::QueueItem;
    use crate::watch_db_sync::WatchStore;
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
                "nova-watch-sync-host-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self {
                path: dir.join("library.sqlite3"),
                dir,
            }
        }

        fn shared(&self) -> Arc<Mutex<LibraryDb>> {
            Arc::new(Mutex::new(LibraryDb::open(&self.path).unwrap()))
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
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

    fn row(db: &Arc<Mutex<LibraryDb>>, id: i64) -> Option<WatchState> {
        db.lock().unwrap().load_watch_state(id).unwrap()
    }

    fn save(db: &Arc<Mutex<LibraryDb>>, id: i64, state: &WatchState) {
        db.lock().unwrap().save_watch_state(id, state).unwrap();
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

    #[test]
    fn playback_updates_are_persisted_and_throttled() {
        let temp = TempDb::new("throttle");
        let db = temp.shared();
        let id = seed(&db.lock().unwrap(), "C:\\videos\\one.mkv");
        let mut host = WatchSyncHost::start(db.clone(), &mut Settings::default(), 0).unwrap();

        host.set_item(id);
        host.observe(10.0, 100.0, 1.25, 1_000);
        let first = row(&db, id).unwrap();
        assert_eq!(first.position_seconds, 10.0);
        assert_eq!(first.playback_speed, 1.25);
        assert_eq!(first.duration_seconds, Some(100.0));

        host.observe(20.0, 100.0, 1.5, 1_002);
        assert_eq!(row(&db, id).unwrap().position_seconds, 10.0, "throttled");

        host.observe(30.0, 100.0, 1.5, 1_010);
        let saved = row(&db, id).unwrap();
        assert_eq!(saved.position_seconds, 30.0);
        assert_eq!(saved.playback_speed, 1.5, "latest speed wins");
    }

    #[test]
    fn startup_reconciliation_uses_newest_wins_and_protects_completed_rows() {
        let temp = TempDb::new("precedence");
        let db = temp.shared();
        let path = "C:\\videos\\two.mkv";
        let id = seed(&db.lock().unwrap(), path);
        save(&db, id, &state(30.0, Some(100.0), 100));

        let mut settings = Settings::default();
        settings.resume_positions.insert(path.into(), 60.0);
        settings.resume_speeds.insert(path.into(), 1.5);
        let host = WatchSyncHost::start(db.clone(), &mut settings, 200).unwrap();
        assert_eq!(host.startup_report().imported.staged.len(), 1);
        assert_eq!(
            row(&db, id).unwrap().position_seconds,
            60.0,
            "settings newer"
        );
        assert_eq!(settings.resume_positions.get(path), Some(&60.0));

        save(&db, id, &state(80.0, Some(100.0), 300));
        let mut newer_db = Settings::default();
        newer_db.resume_positions.insert(path.into(), 60.0);
        newer_db.resume_speeds.insert(path.into(), 1.5);
        let host = WatchSyncHost::start(db.clone(), &mut newer_db, 200).unwrap();
        assert!(host.startup_report().imported.staged.is_empty());
        assert!(host
            .startup_report()
            .imported
            .cleared_settings
            .contains(&path.to_owned()));
        assert_eq!(row(&db, id).unwrap().position_seconds, 80.0, "DB newer");
        assert_eq!(newer_db.resume_positions.get(path), Some(&80.0));

        save(
            &db,
            id,
            &WatchState {
                completed: true,
                ..state(100.0, Some(100.0), 999)
            },
        );
        let mut completed = Settings::default();
        completed.resume_positions.insert(path.into(), 60.0);
        completed.resume_speeds.insert(path.into(), 1.5);
        WatchSyncHost::start(db.clone(), &mut completed, 1_000).unwrap();
        assert!(!completed.resume_positions.contains_key(path));
        assert!(!completed.resume_speeds.contains_key(path));
    }

    #[test]
    fn finish_marks_completed_and_clears_resume() {
        let temp = TempDb::new("finish");
        let db = temp.shared();
        let path = "C:\\videos\\three.mkv";
        let id = seed(&db.lock().unwrap(), path);
        let mut settings = Settings::default();
        settings.resume_positions.insert(path.into(), 10.0);
        settings.resume_speeds.insert(path.into(), 1.25);
        let mut host = WatchSyncHost::start(db.clone(), &mut settings, 100).unwrap();

        host.set_item(path);
        host.observe(30.0, 100.0, 1.25, 200);
        let report = host.finish(&mut settings, 201).unwrap();

        let saved = row(&db, id).unwrap();
        assert!(saved.completed);
        assert_eq!(saved.position_seconds, 100.0);
        assert_eq!(report.cleared_resume, vec![path.to_owned()]);
        assert!(!settings.resume_positions.contains_key(path));
        assert!(!settings.resume_speeds.contains_key(path));
    }

    #[test]
    fn shutdown_flushes_pending_state() {
        let temp = TempDb::new("shutdown");
        let db = temp.shared();
        let id = seed(&db.lock().unwrap(), "C:\\videos\\four.mkv");
        let mut host = WatchSyncHost::start(db.clone(), &mut Settings::default(), 0).unwrap();

        host.set_item(id);
        host.observe(5.0, 100.0, 1.0, 1_000);
        host.observe(6.0, 100.0, 1.0, 1_001);
        assert_eq!(row(&db, id).unwrap().position_seconds, 5.0, "still pending");

        let report = host.shutdown().unwrap();
        assert_eq!(report.written.len(), 1);
        assert_eq!(row(&db, id).unwrap().position_seconds, 6.0);
    }

    #[test]
    fn missing_items_never_get_a_watch_row() {
        let temp = TempDb::new("missing");
        let db = temp.shared();
        let missing = seed(&db.lock().unwrap(), "C:\\videos\\gone.mkv");
        let present = seed(&db.lock().unwrap(), "C:\\videos\\present.mkv");
        db.lock().unwrap().set_item_missing(missing, true).unwrap();
        let mut host = WatchSyncHost::start(db.clone(), &mut Settings::default(), 0).unwrap();

        host.set_item(missing);
        host.observe(20.0, 100.0, 1.0, 1_000);
        host.flush().unwrap();
        assert_eq!(row(&db, missing), None, "scan-flagged item stays rowless");

        host.set_item(present);
        host.observe(20.0, 100.0, 1.0, 1_001);
        host.flush().unwrap();
        assert_eq!(row(&db, present).unwrap().position_seconds, 20.0);
    }

    #[test]
    fn network_locations_and_safe_keys_map_to_no_row() {
        let temp = TempDb::new("network");
        let db = temp.shared();
        let url = "https://user:hunter2@secret.example.com/video?token=abc123";
        let key = QueueItem::from_location(url).safe_key();
        let mut settings = Settings::default();
        settings.resume_positions.insert(key.clone(), 42.0);
        settings.resume_speeds.insert(key.clone(), 1.5);
        let mut host = WatchSyncHost::start(db.clone(), &mut settings, 100).unwrap();

        host.set_item(key);
        host.observe(42.0, 100.0, 1.0, 200);
        host.set_item(url);
        host.observe(50.0, 100.0, 1.0, 210);
        let report = host.flush().unwrap();

        assert!(report.written.is_empty());
        assert!(LibraryDbWatchStore::new(db.clone())
            .all()
            .unwrap()
            .is_empty());
        assert!(report
            .cleared_resume
            .iter()
            .all(|item| !item.contains("hunter2")));
        assert!(!format!("{settings:?}").contains("hunter2"));
        assert!(!format!("{report:?}").contains("token=abc123"));
    }
}

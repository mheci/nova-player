//! UI-free watch-state synchronizer.
//!
//! Bridges playback updates to persisted [`WatchState`] rows and the legacy
//! per-file resume maps in [`crate::settings::Settings`]. The caller supplies
//! the clock and a [`WatchStore`] implementation, so nothing here owns a DB
//! connection, reads a file or touches GPUI. Writes are coalesced per item and
//! throttled; pause/stop/finish are immediate, and a failed batch stays queued
//! for the next flush instead of being dropped.

use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::fmt;
use std::path::Path;

use crate::library_db::WatchState;
use crate::playback_session::{QueueItem, NEAR_END_SECS, NEAR_START_SECS, WATCH_THROTTLE_SECS};
use crate::player::path_key;
use crate::settings::Settings;
use crate::watch_state_ui::{merge_candidates, merge_sources, WatchCandidate, WatchOrigin};

/// Persistence boundary. `&self` matches `LibraryDb`, so an adapter can hold
/// the connection with interior mutability; tests use a fake in-memory store.
pub trait WatchStore {
    /// Row written by an explicit user action or a previous sync, if any.
    fn load(&self, item_id: i64) -> Result<Option<WatchState>, String>;
    /// All rows, used when projecting the DB into Settings.
    fn all(&self) -> Result<Vec<(i64, WatchState)>, String>;
    /// Resolve a playback path or Settings key to an indexed item.
    fn resolve_path(&self, path: &str) -> Result<Option<i64>, String>;
    /// Original path for a settings key, when the item is indexed.
    fn path_for_item(&self, item_id: i64) -> Option<String>;
    /// Whether the item is known but was flagged missing by a scan.
    fn is_missing(&self, item_id: i64) -> Result<bool, String>;
    /// Persist a batch. Callers treat a failure as "none of these were written".
    fn save_batch(&self, rows: &[(i64, WatchState)]) -> Result<(), String>;
}

#[derive(Debug)]
pub enum SyncError {
    Store(String),
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(message) => write!(f, "watch state write failed: {message}"),
        }
    }
}

impl StdError for SyncError {}

/// Which identity a playback update refers to. Paths are resolved through the
/// store; `Path` may also be an already-safe Settings key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchItem {
    Id(i64),
    Path(String),
}

impl WatchItem {
    fn key(&self) -> String {
        match self {
            Self::Id(id) => format!("id:{id}"),
            Self::Path(path) => format!("path:{}", path_key(Path::new(path))),
        }
    }

    /// Key as used by `Settings::resume_positions` / `resume_speeds`.
    fn safe_key(&self) -> String {
        match self {
            Self::Id(id) => format!("id:{id}"),
            Self::Path(path) => QueueItem::from_location(path.clone()).safe_key(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackUpdate {
    pub item: WatchItem,
    pub position: f64,
    /// Seconds; `<= 0` or non-finite means unknown.
    pub duration: f64,
    pub speed: f32,
    /// End of playback: mark completed and drop the resume point.
    pub finished: bool,
    /// Unix seconds supplied by the caller.
    pub now: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncConfig {
    /// Minimum gap between periodic writes.
    pub throttle_secs: i64,
    /// Allow creating a row for an item with no existing state.
    pub allow_upsert: bool,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            throttle_secs: WATCH_THROTTLE_SECS,
            allow_upsert: false,
        }
    }
}

/// What a successful flush wrote, and which Settings resume keys to clear.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FlushReport {
    pub written: Vec<(i64, WatchState)>,
    pub cleared_resume: Vec<String>,
}

/// Result of reconciling the legacy Settings resume maps into the DB.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SettingsImport {
    pub staged: Vec<(i64, WatchState)>,
    /// Settings entries that lost to a newer (or manually set) DB row.
    pub cleared_settings: Vec<String>,
}

#[derive(Debug, Clone)]
struct WriteOp {
    item_id: i64,
    state: WatchState,
    safe_key: String,
    at: i64,
}

#[derive(Debug, Clone)]
struct Pending {
    item_id: i64,
    key: String,
    safe_key: String,
    state: WatchState,
    at: i64,
}

pub struct WatchDbSync<S: WatchStore> {
    store: S,
    config: SyncConfig,
    /// Identity of the item the host is currently playing. Updates for any
    /// other item are stale and are ignored.
    active: Option<String>,
    pending: Option<Pending>,
    /// Writes not yet confirmed by the store (throttle is not involved here).
    queued: Vec<WriteOp>,
    last_saved_at: i64,
    saved_positions: BTreeMap<i64, f64>,
}

impl<S: WatchStore> WatchDbSync<S> {
    pub fn new(store: S) -> Self {
        Self::with_config(store, SyncConfig::default())
    }

    pub fn with_config(store: S, config: SyncConfig) -> Self {
        Self {
            store,
            config,
            active: None,
            pending: None,
            queued: Vec::new(),
            last_saved_at: 0,
            saved_positions: BTreeMap::new(),
        }
    }

    /// Switch playback to `item`. The previous item's pending state is flushed
    /// so its progress is not lost; later updates for it are stale.
    pub fn set_item(&mut self, item: WatchItem) {
        if self.active.as_deref() != Some(item.key().as_str()) {
            let _ = self.flush();
            self.active = Some(item.key());
        }
    }

    /// Record a playback update. A tick is written only when the throttle
    /// allows it; `finished` always writes immediately.
    pub fn observe(&mut self, update: PlaybackUpdate) {
        let key = update.item.key();
        if self.active.as_ref().is_some_and(|active| active != &key) {
            return;
        }
        let Some(item_id) = self.resolve(&update.item) else {
            return;
        };
        if !self.eligible(item_id) {
            return;
        }
        let mut state = self.state_for(item_id, &update);
        if update.finished {
            if let Some(duration) = state.duration_seconds.filter(|d| *d > 0.0) {
                state.position_seconds = duration.max(state.position_seconds);
            }
        }
        let at = update.now.max(0);
        match self.pending.as_mut() {
            Some(pending) if pending.key == key => {
                pending.state = coalesce(&pending.state, &state);
                pending.at = at;
            }
            _ => {
                self.pending = Some(Pending {
                    item_id,
                    safe_key: update.item.safe_key(),
                    key,
                    state,
                    at,
                });
            }
        }
        if update.finished || self.due(update.now) {
            let _ = self.flush();
        }
    }

    /// Immediate save on a pause event; failures stay queued for retry.
    pub fn pause(&mut self, now: i64) -> Result<FlushReport, SyncError> {
        self.flush_now(now)
    }

    /// Immediate save on a stop event.
    pub fn stop(&mut self, now: i64) -> Result<FlushReport, SyncError> {
        self.flush_now(now)
    }

    /// Immediate save that marks the active item completed and clears resume.
    pub fn finish(&mut self, now: i64) -> Result<FlushReport, SyncError> {
        if let Some(pending) = self.pending.as_mut() {
            pending.state.completed = true;
            if let Some(duration) = pending.state.duration_seconds.filter(|d| *d > 0.0) {
                pending.state.position_seconds = duration.max(pending.state.position_seconds);
            }
        }
        self.flush_now(now)
    }

    /// Write everything currently pending, including items queued by an
    /// earlier failure or a Settings import, as one batch.
    pub fn flush(&mut self) -> Result<FlushReport, SyncError> {
        let mut ops = std::mem::take(&mut self.queued);
        let mut report = FlushReport::default();
        if let Some(pending) = self.pending.take() {
            ops.push(WriteOp {
                item_id: pending.item_id,
                state: pending.state,
                safe_key: pending.safe_key,
                at: pending.at,
            });
        }
        if ops.is_empty() {
            return Ok(report);
        }
        let rows: Vec<_> = ops
            .iter()
            .map(|op| (op.item_id, op.state.clone()))
            .collect();
        if let Err(message) = self.store.save_batch(&rows) {
            self.queued = ops;
            return Err(SyncError::Store(message));
        }
        for op in &ops {
            self.saved_positions
                .insert(op.item_id, op.state.position_seconds);
            self.last_saved_at = self.last_saved_at.max(op.at);
            report.written.push((op.item_id, op.state.clone()));
            if op.state.completed {
                report.cleared_resume.push(op.safe_key.clone());
            }
        }
        Ok(report)
    }

    /// Final flush on shutdown. A failure keeps every row queued so the host
    /// can retry before dropping the service.
    pub fn shutdown(&mut self) -> Result<FlushReport, SyncError> {
        self.flush()
    }

    /// Project all DB rows into the Settings resume maps. `settings_observed_at`
    /// is the caller's clock for the settings file (e.g. its mtime); conflicts
    /// are resolved newest-wins. Completed rows are manual matches and win
    /// regardless of the settings clock, then drop their resume entries.
    pub fn apply_to_settings(
        &self,
        settings: &mut Settings,
        settings_observed_at: i64,
    ) -> Result<Vec<String>, String> {
        let rows = self.store.all()?;
        let mut cleared = Vec::new();
        for (item_id, state) in rows {
            let Some(path) = self.store.path_for_item(item_id) else {
                continue;
            };
            let mut db = WatchCandidate::from_db(path.clone(), &state);
            if state.completed {
                db.observed_at = db.observed_at.max(settings_observed_at);
            }
            let mut candidates = vec![db];
            if let Some(&position) = settings.resume_positions.get(&path) {
                let speed = settings.resume_speeds.get(&path).copied().unwrap_or(1.0);
                candidates.push(WatchCandidate::from_settings(
                    &path,
                    position,
                    speed,
                    settings_observed_at,
                ));
            }
            let Some(merged) = merge_candidates(&path, candidates) else {
                cleared.push(path);
                continue;
            };
            if merged.completed || !resumable(merged.position, merged.duration.unwrap_or(0.0)) {
                settings.resume_positions.remove(&path);
                settings.resume_speeds.remove(&path);
                cleared.push(path);
            } else {
                settings
                    .resume_positions
                    .insert(path.clone(), merged.position);
                settings.resume_speeds.insert(path, merged.speed as f32);
            }
        }
        Ok(cleared)
    }

    /// Reconcile Settings resume maps into the DB. Newer DB rows win and clear
    /// their stale Settings entry; completed rows are manual matches and are
    /// never overwritten. Items with no row are skipped unless upsert is
    /// allowed, and items flagged missing are never created.
    pub fn import_settings(
        &mut self,
        settings: &Settings,
        settings_observed_at: i64,
    ) -> Result<SettingsImport, String> {
        let mut result = SettingsImport::default();
        for key in settings.resume_positions.keys() {
            let Some(item_id) = self.store.resolve_path(key).ok().flatten() else {
                continue;
            };
            let db = self.store.load(item_id)?;
            if db.as_ref().is_some_and(|state| state.completed) {
                result.cleared_settings.push(key.clone());
                continue;
            }
            let Some(merged) = merge_sources(
                key,
                db.as_ref(),
                &settings.resume_positions,
                &settings.resume_speeds,
                settings_observed_at,
                None,
                -1,
            ) else {
                continue;
            };
            if merged.source == WatchOrigin::Db {
                result.cleared_settings.push(key.clone());
                continue;
            }
            if db.is_none()
                && (!self.config.allow_upsert || self.store.is_missing(item_id).unwrap_or(false))
            {
                continue;
            }
            let state = WatchState {
                position_seconds: merged.position,
                duration_seconds: merged.duration,
                playback_speed: merged.speed,
                completed: merged.completed,
                last_played_at: merged.observed_at.max(0),
            };
            result.staged.push((item_id, state.clone()));
            self.queued.push(WriteOp {
                item_id,
                state,
                safe_key: key.clone(),
                at: merged.observed_at.max(0),
            });
        }
        Ok(result)
    }

    fn due(&self, now: i64) -> bool {
        self.last_saved_at <= 0
            || now.saturating_sub(self.last_saved_at) >= self.config.throttle_secs.max(0)
    }

    fn flush_now(&mut self, now: i64) -> Result<FlushReport, SyncError> {
        if let Some(pending) = self.pending.as_mut() {
            pending.state.last_played_at = now.max(0);
            pending.at = now.max(0);
        }
        self.flush()
    }

    fn resolve(&self, item: &WatchItem) -> Option<i64> {
        match item {
            WatchItem::Id(id) => Some(*id),
            WatchItem::Path(path) => self.store.resolve_path(path).ok().flatten(),
        }
    }

    fn eligible(&self, item_id: i64) -> bool {
        if self.store.load(item_id).ok().flatten().is_some() {
            return true;
        }
        if !self.config.allow_upsert {
            return false;
        }
        !self.store.is_missing(item_id).unwrap_or(false)
    }

    fn state_for(&self, item_id: i64, update: &PlaybackUpdate) -> WatchState {
        let duration = update
            .duration
            .is_finite()
            .then_some(update.duration)
            .filter(|d| *d > 0.0);
        let speed = if update.speed.is_finite() && update.speed > 0.0 {
            update.speed as f64
        } else {
            1.0
        };
        let floor = self
            .saved_positions
            .get(&item_id)
            .copied()
            .or_else(|| {
                self.store
                    .load(item_id)
                    .ok()
                    .flatten()
                    .map(|state| state.position_seconds)
            })
            .unwrap_or(0.0)
            .max(0.0);
        let mut position = if update.position.is_finite() {
            update.position.max(0.0)
        } else {
            0.0
        }
        .max(floor);
        if duration.is_some_and(|duration| floor <= duration) {
            position = position.min(duration.unwrap_or(position));
        }
        WatchState {
            position_seconds: position,
            duration_seconds: duration,
            playback_speed: speed,
            completed: update.finished,
            last_played_at: update.now.max(0),
        }
    }
}

fn coalesce(current: &WatchState, next: &WatchState) -> WatchState {
    WatchState {
        position_seconds: current.position_seconds.max(next.position_seconds),
        duration_seconds: next.duration_seconds.or(current.duration_seconds),
        playback_speed: next.playback_speed,
        completed: current.completed || next.completed,
        last_played_at: current.last_played_at.max(next.last_played_at),
    }
}

fn resumable(position: f64, duration: f64) -> bool {
    position.is_finite()
        && position > NEAR_START_SECS
        && (duration <= 0.0 || position < duration - NEAR_END_SECS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    #[derive(Default)]
    struct FakeStore {
        rows: RefCell<HashMap<i64, WatchState>>,
        paths: RefCell<HashMap<i64, String>>,
        missing: RefCell<std::collections::BTreeSet<i64>>,
        /// When true, the next `save_batch` fails without writing.
        fail: RefCell<bool>,
        batches: RefCell<usize>,
    }

    impl FakeStore {
        fn with_rows(rows: Vec<(i64, WatchState)>) -> Self {
            let paths = rows
                .iter()
                .enumerate()
                .map(|(index, (id, _))| (*id, format!("movie-{}.mkv", index + 1)))
                .collect();
            Self {
                rows: RefCell::new(rows.into_iter().collect()),
                paths: RefCell::new(paths),
                ..Self::default()
            }
        }

        fn state(&self, id: i64) -> WatchState {
            self.rows.borrow().get(&id).expect("missing row").clone()
        }

        fn has(&self, id: i64) -> bool {
            self.rows.borrow().contains_key(&id)
        }

        fn batches(&self) -> usize {
            *self.batches.borrow()
        }

        fn fail_next(&self) {
            *self.fail.borrow_mut() = true;
        }
    }

    impl WatchStore for FakeStore {
        fn load(&self, item_id: i64) -> Result<Option<WatchState>, String> {
            Ok(self.rows.borrow().get(&item_id).cloned())
        }

        fn all(&self) -> Result<Vec<(i64, WatchState)>, String> {
            Ok(self
                .rows
                .borrow()
                .iter()
                .map(|(&id, state)| (id, state.clone()))
                .collect())
        }

        fn resolve_path(&self, path: &str) -> Result<Option<i64>, String> {
            Ok(self
                .paths
                .borrow()
                .iter()
                .find(|(_, value)| value.as_str() == path)
                .map(|(&id, _)| id))
        }

        fn path_for_item(&self, item_id: i64) -> Option<String> {
            self.paths.borrow().get(&item_id).cloned()
        }

        fn is_missing(&self, item_id: i64) -> Result<bool, String> {
            Ok(self.missing.borrow().contains(&item_id))
        }

        fn save_batch(&self, rows: &[(i64, WatchState)]) -> Result<(), String> {
            *self.batches.borrow_mut() += 1;
            if *self.fail.borrow() {
                *self.fail.borrow_mut() = false;
                return Err("disk full".into());
            }
            let mut stored = self.rows.borrow_mut();
            for (id, state) in rows {
                stored.insert(*id, state.clone());
            }
            Ok(())
        }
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
    fn ticks_are_throttled_and_coalesced() {
        let store = FakeStore::with_rows(vec![(7, state(0.0, Some(100.0), 0))]);
        let mut sync = WatchDbSync::new(store);
        let item = WatchItem::Id(7);

        sync.observe(update(item.clone(), 10.0, 1_000));
        assert_eq!(sync.store.state(7).position_seconds, 10.0);
        sync.observe(update(item.clone(), 20.0, 1_002));
        sync.observe(update(item.clone(), 30.0, 1_005));
        assert_eq!(sync.store.state(7).position_seconds, 10.0);
        assert_eq!(sync.store.batches(), 1);

        sync.observe(update(item, 40.0, 1_010));
        assert_eq!(sync.store.state(7).position_seconds, 40.0);
        assert_eq!(sync.store.state(7).playback_speed, 1.25);
        assert_eq!(sync.store.batches(), 2);
    }

    #[test]
    fn pause_writes_immediately() {
        let store = FakeStore::with_rows(vec![(7, state(0.0, Some(100.0), 0))]);
        let mut sync = WatchDbSync::new(store);
        let item = WatchItem::Id(7);

        sync.observe(update(item.clone(), 10.0, 1_000));
        sync.observe(update(item, 20.0, 1_001));
        assert_eq!(sync.store.state(7).position_seconds, 10.0);
        sync.pause(1_001).unwrap();
        assert_eq!(sync.store.state(7).position_seconds, 20.0);
        assert_eq!(sync.store.state(7).last_played_at, 1_001);
    }

    #[test]
    fn stop_and_finish_are_immediate_and_completed_clears_resume() {
        let store = FakeStore::with_rows(vec![(7, state(0.0, Some(100.0), 0))]);
        let mut sync = WatchDbSync::new(store);
        let item = WatchItem::Path("movie-1.mkv".into());

        sync.observe(update(item.clone(), 10.0, 1_000));
        sync.observe(update(item.clone(), 20.0, 1_001));
        sync.stop(1_001).unwrap();
        assert_eq!(sync.store.state(7).position_seconds, 20.0);

        sync.observe(update(item, 30.0, 1_002));
        let report = sync.finish(1_002).unwrap();
        let row = sync.store.state(7);
        assert!(row.completed);
        assert_eq!(row.position_seconds, 100.0);
        assert_eq!(report.cleared_resume, vec!["movie-1.mkv".to_owned()]);
    }

    #[test]
    fn position_never_regresses_and_respects_duration() {
        let store = FakeStore::with_rows(vec![(7, state(40.0, Some(100.0), 100))]);
        let mut sync = WatchDbSync::new(store);
        let item = WatchItem::Id(7);

        sync.observe(update(item.clone(), 10.0, 101));
        assert_eq!(sync.store.state(7).position_seconds, 40.0);
        sync.finish(102).unwrap();
        sync.observe(update(item, 500.0, 103));
        sync.flush().unwrap();
        assert_eq!(
            sync.store.state(7).position_seconds,
            100.0,
            "clamped to duration"
        );
    }

    #[test]
    fn settings_merge_is_newest_wins_and_keeps_manual_db_rows() {
        let store = FakeStore::with_rows(vec![(
            7,
            WatchState {
                position_seconds: 30.0,
                duration_seconds: Some(100.0),
                playback_speed: 1.0,
                completed: false,
                last_played_at: 100,
            },
        )]);
        let mut sync = WatchDbSync::new(store);
        let mut settings = Settings::default();
        settings.resume_positions.insert("movie-1.mkv".into(), 60.0);
        settings.resume_speeds.insert("movie-1.mkv".into(), 1.5);

        let newer_settings = sync.import_settings(&settings, 200).unwrap();
        assert_eq!(newer_settings.staged.len(), 1);
        assert_eq!(newer_settings.staged[0].1.position_seconds, 60.0);
        sync.flush().unwrap();
        assert_eq!(sync.store.state(7).position_seconds, 60.0);

        let mut db_newer = sync.store.state(7);
        db_newer.position_seconds = 80.0;
        db_newer.last_played_at = 300;
        sync.store.rows.borrow_mut().insert(7, db_newer);
        let stale = sync.import_settings(&settings, 200).unwrap();
        assert!(stale.staged.is_empty());
        assert_eq!(stale.cleared_settings, vec!["movie-1.mkv".to_owned()]);

        let mut manual = sync.store.state(7);
        manual.completed = true;
        sync.store.rows.borrow_mut().insert(7, manual);
        let protected = sync.import_settings(&settings, 999).unwrap();
        assert!(protected.staged.is_empty());
        assert_eq!(protected.cleared_settings, vec!["movie-1.mkv".to_owned()]);
        assert!(sync.store.state(7).completed);
    }

    #[test]
    fn db_rows_project_into_settings_and_drop_completed() {
        let store = FakeStore::with_rows(vec![
            (7, state(30.0, Some(100.0), 200)),
            (
                8,
                WatchState {
                    completed: true,
                    ..state(100.0, Some(100.0), 300)
                },
            ),
        ]);
        let sync = WatchDbSync::new(store);
        let mut settings = Settings::default();
        settings.resume_positions.insert("movie-1.mkv".into(), 10.0);
        settings.resume_positions.insert("movie-2.mkv".into(), 50.0);
        settings.resume_speeds.insert("movie-2.mkv".into(), 1.5);

        let cleared = sync.apply_to_settings(&mut settings, 100).unwrap();
        assert_eq!(settings.resume_positions.get("movie-1.mkv"), Some(&30.0));
        assert!(!settings.resume_positions.contains_key("movie-2.mkv"));
        assert!(!settings.resume_speeds.contains_key("movie-2.mkv"));
        assert!(cleared.contains(&"movie-2.mkv".to_owned()));
    }

    #[test]
    fn stale_updates_for_a_replaced_item_are_rejected() {
        let store = FakeStore::with_rows(vec![
            (7, state(0.0, Some(100.0), 0)),
            (8, state(0.0, Some(100.0), 0)),
        ]);
        let mut sync = WatchDbSync::new(store);
        sync.observe(update(WatchItem::Id(7), 20.0, 1_000));
        sync.set_item(WatchItem::Id(8));
        sync.observe(update(WatchItem::Id(7), 90.0, 1_001));
        assert_eq!(
            sync.store.state(7).position_seconds,
            20.0,
            "stale tick ignored"
        );
        assert_eq!(
            sync.store.state(8).position_seconds,
            0.0,
            "stale item 8 row untouched"
        );

        sync.observe(update(WatchItem::Id(8), 15.0, 1_002));
        sync.flush().unwrap();
        assert_eq!(
            sync.store.state(8).position_seconds,
            15.0,
            "new current item writes"
        );
    }

    #[test]
    fn flush_and_shutdown_persist_everything_pending() {
        let store = FakeStore::with_rows(vec![(7, state(0.0, Some(100.0), 0))]);
        let mut sync = WatchDbSync::new(store);
        sync.observe(update(WatchItem::Id(7), 5.0, 1_000));
        sync.observe(update(WatchItem::Id(7), 6.0, 1_001));
        let report = sync.flush().unwrap();
        assert_eq!(report.written.len(), 1);
        assert_eq!(sync.store.state(7).position_seconds, 6.0);

        sync.observe(update(WatchItem::Id(7), 7.0, 1_005));
        assert_eq!(sync.store.state(7).position_seconds, 6.0, "still throttled");
        let final_report = sync.shutdown().unwrap();
        assert_eq!(final_report.written.len(), 1);
        assert_eq!(sync.store.state(7).position_seconds, 7.0);
    }

    #[test]
    fn failed_batches_are_retried_without_losing_rows() {
        let store = FakeStore::with_rows(vec![(7, state(0.0, Some(100.0), 0))]);
        let mut sync = WatchDbSync::new(store);
        sync.observe(update(WatchItem::Id(7), 5.0, 1_000));
        sync.observe(update(WatchItem::Id(7), 9.0, 1_001));
        sync.store.fail_next();

        // The 1_001 tick was throttled, so this flush is the first write and it fails.
        assert!(sync.flush().is_err());
        assert_eq!(sync.store.state(7).position_seconds, 5.0);
        let retry = sync.flush().unwrap();
        assert_eq!(retry.written.len(), 1);
        assert_eq!(sync.store.state(7).position_seconds, 9.0);
    }

    #[test]
    fn finished_update_marks_completed_and_clears_settings_resume() {
        let store = FakeStore::with_rows(vec![(7, state(0.0, Some(100.0), 0))]);
        let mut sync = WatchDbSync::new(store);
        let item = WatchItem::Path("movie-1.mkv".into());
        let mut settings = Settings::default();
        settings.resume_positions.insert("movie-1.mkv".into(), 10.0);

        let mut finished = update(item, 30.0, 1_000);
        finished.finished = true;
        sync.observe(finished);
        let row = sync.store.state(7);
        assert!(row.completed);
        assert_eq!(row.position_seconds, 100.0);

        sync.apply_to_settings(&mut settings, 999).unwrap();
        assert!(!settings.resume_positions.contains_key("movie-1.mkv"));
    }

    #[test]
    fn missing_items_do_not_create_rows_unless_upsert_allowed() {
        let store = FakeStore::default();
        store.missing.borrow_mut().insert(9);
        store.paths.borrow_mut().insert(9, "movie-9.mkv".into());
        let mut sync = WatchDbSync::new(store);
        sync.observe(update(WatchItem::Id(9), 20.0, 1_000));
        assert!(!sync.store.has(9), "missing item stays rowless");

        let store = FakeStore::default();
        store.paths.borrow_mut().insert(9, "movie-9.mkv".into());
        let mut sync = WatchDbSync::with_config(
            store,
            SyncConfig {
                allow_upsert: true,
                ..SyncConfig::default()
            },
        );
        sync.observe(update(WatchItem::Id(9), 20.0, 1_000));
        assert_eq!(sync.store.state(9).position_seconds, 20.0);
    }
}

//! UI-free persistence for playback statistics.
//!
//! [`StatsStore`] is the only I/O boundary; [`StatsPersister`] owns the policy:
//! versioned snapshots, redacted keys, bounded files, max-per-counter merge on
//! startup, throttled writes and a final shutdown flush. Nothing here reads a
//! clock, touches GPUI or sends telemetry — callers supply timestamps.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::diag;
use crate::playback_session::WATCH_THROTTLE_SECS;
use crate::playback_stats::{
    earliest, safe_key, sanitize_aggregate, sanitize_bucket, sanitize_media, write_atomic,
    AggregateStats, Bucket, Counters, MediaStats,
};

pub const STATS_FILE_NAME: &str = "playback-stats.json";
pub const STATS_SCHEMA_VERSION: u32 = 1;
/// Per-map cap, matching the bounds in `playback_stats`.
const MAX_ENTRIES: usize = 5000;
const DEFAULT_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Versioned, schema-free snapshot. Item keys are redacted by
/// `safe_key` on every read and write, so a raw URL or token never lands on disk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatsSnapshot {
    pub version: u32,
    pub aggregate: AggregateStats,
    /// Redacted key to stats, most-recently-used first.
    pub items: Vec<(String, MediaStats)>,
    pub daily: Vec<Bucket>,
    pub weekly: Vec<Bucket>,
}

impl Default for StatsSnapshot {
    fn default() -> Self {
        Self {
            version: STATS_SCHEMA_VERSION,
            aggregate: AggregateStats {
                counters: Counters::default(),
                first_played_at: 0,
                last_played_at: 0,
            },
            items: Vec::new(),
            daily: Vec::new(),
            weekly: Vec::new(),
        }
    }
}

impl StatsSnapshot {
    /// Normalise keys and values, deduplicate by key/bucket start and apply the
    /// entry caps. Called on both load and save so a hostile snapshot cannot
    /// smuggle a URL or an unbounded map past the store.
    pub fn sanitized(&self) -> Self {
        Self {
            version: STATS_SCHEMA_VERSION,
            aggregate: sanitize_aggregate(self.aggregate.clone()),
            items: sanitized_items(
                self.items
                    .iter()
                    .map(|(key, stats)| (key.clone(), stats.clone())),
            ),
            daily: sanitized_buckets(self.daily.iter().copied()),
            weekly: sanitized_buckets(self.weekly.iter().copied()),
        }
    }
}

/// Persistence boundary. `&self` matches `WatchStore`, so a DB adapter can hold
/// the connection behind interior mutability and tests use an in-memory fake.
pub trait StatsStore {
    fn load(&self) -> Result<Option<StatsSnapshot>, String>;
    fn save(&self, snapshot: &StatsSnapshot) -> Result<(), String>;
}

/// JSON file adapter. Reads are defensive: missing, corrupt, oversized and
/// future-version snapshots are treated as "no saved stats" rather than
/// aborting startup; writes check the byte cap before an atomic replace.
#[derive(Debug, Clone)]
pub struct FileStatsStore {
    dir: PathBuf,
    max_bytes: usize,
}

impl FileStatsStore {
    pub fn new(dir: impl Into<PathBuf>, max_bytes: usize) -> Self {
        Self {
            dir: dir.into(),
            max_bytes,
        }
    }

    pub fn with_dir(dir: impl Into<PathBuf>) -> Self {
        Self::new(dir, DEFAULT_MAX_BYTES)
    }

    fn path(&self) -> PathBuf {
        self.dir.join(STATS_FILE_NAME)
    }
}

impl StatsStore for FileStatsStore {
    fn load(&self) -> Result<Option<StatsSnapshot>, String> {
        let path = self.path();
        let Ok(metadata) = fs::metadata(&path) else {
            return Ok(None);
        };
        if !metadata.is_file() || metadata.len() as usize > self.max_bytes {
            diag::warn("playback stats store: snapshot is not a bounded file; ignoring");
            return Ok(None);
        }
        let bytes = fs::read(&path).map_err(|error| format!("read stats snapshot: {error}"))?;
        let snapshot = match serde_json::from_slice::<StatsSnapshot>(&bytes) {
            Ok(snapshot) if snapshot.version == STATS_SCHEMA_VERSION => snapshot,
            Ok(_) => {
                diag::warn("playback stats store: ignoring unsupported snapshot version");
                return Ok(None);
            }
            Err(error) => {
                diag::warn(format_args!(
                    "playback stats store: ignoring corrupt snapshot: {error}"
                ));
                return Ok(None);
            }
        };
        Ok(Some(snapshot.sanitized()))
    }

    fn save(&self, snapshot: &StatsSnapshot) -> Result<(), String> {
        let clean = snapshot.sanitized();
        let bytes = serde_json::to_vec(&clean)
            .map_err(|error| format!("encode stats snapshot: {error}"))?;
        if bytes.len() > self.max_bytes {
            return Err("playback stats snapshot exceeds the disk size cap".into());
        }
        write_atomic(&self.path(), &bytes).map_err(|error| format!("write stats snapshot: {error}"))
    }
}

/// Startup merge: counters take the max, recency wins, and the earliest
/// first-play timestamp survives. Neither side overwrites the other's detail.
pub fn merge_snapshots(current: StatsSnapshot, stored: StatsSnapshot) -> StatsSnapshot {
    let current = current.sanitized();
    let stored = stored.sanitized();

    let mut aggregate = current.aggregate;
    aggregate.counters.merge_max(&stored.aggregate.counters);
    aggregate.first_played_at =
        earliest(aggregate.first_played_at, stored.aggregate.first_played_at);
    aggregate.last_played_at = aggregate
        .last_played_at
        .max(stored.aggregate.last_played_at);

    StatsSnapshot {
        version: STATS_SCHEMA_VERSION,
        aggregate,
        items: sanitized_items(current.items.into_iter().chain(stored.items)),
        daily: sanitized_buckets(current.daily.into_iter().chain(stored.daily)),
        weekly: sanitized_buckets(current.weekly.into_iter().chain(stored.weekly)),
    }
}

fn sanitized_items(
    items: impl IntoIterator<Item = (String, MediaStats)>,
) -> Vec<(String, MediaStats)> {
    let mut unique: BTreeMap<String, MediaStats> = BTreeMap::new();
    for (key, stats) in items {
        let key = safe_key(&key);
        if key.is_empty() {
            continue;
        }
        let stats = sanitize_media(stats);
        match unique.get_mut(&key) {
            Some(existing) => existing.merge_max(&stats),
            None => {
                unique.insert(key, stats);
            }
        }
    }
    let mut items: Vec<_> = unique.into_iter().collect();
    // shortcut: the cap keeps the most recent items, so an unbounded file
    // cannot exhaust memory; upgrade to LRU-based eviction if eviction count
    // needs to survive a restart.
    items.sort_by(|a, b| {
        b.1.last_played_at
            .cmp(&a.1.last_played_at)
            .then_with(|| a.0.cmp(&b.0))
    });
    items.truncate(MAX_ENTRIES);
    items
}

fn sanitized_buckets(buckets: impl IntoIterator<Item = Bucket>) -> Vec<Bucket> {
    let mut unique: BTreeMap<i64, Bucket> = BTreeMap::new();
    for bucket in buckets {
        if bucket.start < 0 {
            continue;
        }
        let clean = sanitize_bucket(bucket);
        match unique.get_mut(&clean.start) {
            Some(existing) => {
                existing.plays = existing.plays.max(clean.plays);
                existing.completions = existing.completions.max(clean.completions);
                existing.watched_seconds = existing.watched_seconds.max(clean.watched_seconds);
            }
            None => {
                unique.insert(clean.start, clean);
            }
        }
    }
    while unique.len() > MAX_ENTRIES {
        unique.pop_first();
    }
    unique.into_values().collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlushConfig {
    /// Minimum gap between periodic writes; zero writes on every offer.
    pub throttle_secs: i64,
}

impl Default for FlushConfig {
    fn default() -> Self {
        Self {
            throttle_secs: WATCH_THROTTLE_SECS,
        }
    }
}

/// Throttled writes with a final flush. A failed save leaves the newest
/// snapshot pending so the next offer or shutdown retries it.
pub struct StatsPersister<S: StatsStore> {
    store: S,
    config: FlushConfig,
    pending: Option<Pending>,
    last_saved_at: i64,
}

#[derive(Debug, Clone)]
struct Pending {
    snapshot: StatsSnapshot,
    at: i64,
}

impl<S: StatsStore> StatsPersister<S> {
    pub fn new(store: S) -> Self {
        Self::with_config(store, FlushConfig::default())
    }

    pub fn with_config(store: S, config: FlushConfig) -> Self {
        Self {
            store,
            config,
            pending: None,
            last_saved_at: 0,
        }
    }

    /// Merge the stored snapshot into `current` at startup and stage the
    /// result, so the first write consolidates rather than overwrites.
    pub fn start(&mut self, current: StatsSnapshot) -> Result<StatsSnapshot, String> {
        let stored = self.store.load()?;
        let merged = match stored {
            Some(stored) => merge_snapshots(current, stored),
            None => current.sanitized(),
        };
        self.pending = Some(Pending {
            snapshot: merged.clone(),
            at: 0,
        });
        Ok(merged)
    }

    /// Stage the newest snapshot; write only when the throttle allows it.
    /// Returns whether a write happened.
    pub fn offer(&mut self, snapshot: StatsSnapshot, now: i64) -> Result<bool, String> {
        self.pending = Some(Pending {
            snapshot,
            at: now.max(0),
        });
        if self.due(now) {
            return self.flush();
        }
        Ok(false)
    }

    /// Write the pending snapshot now, ignoring the throttle.
    pub fn flush(&mut self) -> Result<bool, String> {
        let Some(pending) = self.pending.as_ref() else {
            return Ok(false);
        };
        self.store.save(&pending.snapshot)?;
        self.last_saved_at = self.last_saved_at.max(pending.at);
        self.pending = None;
        Ok(true)
    }

    /// Final write on shutdown. A failure keeps the snapshot pending.
    pub fn shutdown(&mut self) -> Result<bool, String> {
        self.flush()
    }

    fn due(&self, now: i64) -> bool {
        self.last_saved_at <= 0
            || now.saturating_sub(self.last_saved_at) >= self.config.throttle_secs.max(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "nova-stats-store-test-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    const ITEM: &str = "C:\\videos\\a.mkv";

    fn counters(plays: u64) -> Counters {
        Counters {
            play_count: plays,
            completion_count: plays / 2,
            total_watched_seconds: plays as f64 * 10.0,
            position_sum: plays as f64 * 5.0,
            position_samples: plays,
        }
    }

    fn media(key: &str, plays: u64, first: i64, last: i64) -> (String, MediaStats) {
        (
            key.to_owned(),
            MediaStats {
                counters: counters(plays),
                first_played_at: first,
                last_played_at: last,
                last_position: plays as f64,
                last_event_at: last,
            },
        )
    }

    fn snapshot(key: &str, plays: u64, first: i64, last: i64) -> StatsSnapshot {
        StatsSnapshot {
            aggregate: AggregateStats {
                counters: counters(plays),
                first_played_at: first,
                last_played_at: last,
            },
            items: vec![media(key, plays, first, last)],
            daily: vec![Bucket {
                start: last / 86_400 * 86_400,
                plays,
                completions: plays / 2,
                watched_seconds: plays as f64 * 10.0,
            }],
            weekly: Vec::new(),
            ..StatsSnapshot::default()
        }
    }

    #[derive(Default)]
    struct FakeStore {
        saved: RefCell<Vec<StatsSnapshot>>,
        stored: RefCell<Option<StatsSnapshot>>,
        fail: RefCell<bool>,
    }

    impl FakeStore {
        fn with_stored(snapshot: StatsSnapshot) -> Self {
            Self {
                stored: RefCell::new(Some(snapshot)),
                ..Self::default()
            }
        }

        fn saves(&self) -> usize {
            self.saved.borrow().len()
        }

        fn latest(&self) -> StatsSnapshot {
            self.saved.borrow().last().expect("no save").clone()
        }

        fn fail_next(&self) {
            *self.fail.borrow_mut() = true;
        }
    }

    impl StatsStore for FakeStore {
        fn load(&self) -> Result<Option<StatsSnapshot>, String> {
            Ok(self.stored.borrow().clone())
        }

        fn save(&self, snapshot: &StatsSnapshot) -> Result<(), String> {
            if *self.fail.borrow() {
                *self.fail.borrow_mut() = false;
                return Err("disk full".into());
            }
            self.saved.borrow_mut().push(snapshot.clone());
            *self.stored.borrow_mut() = Some(snapshot.clone());
            Ok(())
        }
    }

    #[test]
    fn file_store_round_trips_a_versioned_snapshot() {
        let temp = TempDir::new("roundtrip");
        let store = FileStatsStore::with_dir(&temp.path);
        let snapshot = snapshot(ITEM, 4, 100, 900);

        assert!(store.load().unwrap().is_none());
        store.save(&snapshot).unwrap();

        let loaded = store.load().unwrap().unwrap();
        assert_eq!(loaded.version, STATS_SCHEMA_VERSION);
        assert_eq!(loaded.aggregate.counters.play_count, 4);
        assert_eq!(loaded.items, snapshot.items);
        assert_eq!(loaded.daily, snapshot.daily);
    }

    #[test]
    fn merge_takes_max_counters_and_newest_recency() {
        let older = snapshot(ITEM, 2, 100, 300);
        let newer = snapshot(ITEM, 5, 200, 900);
        let merged = merge_snapshots(older.clone(), newer.clone());

        assert_eq!(merged.version, STATS_SCHEMA_VERSION);
        assert_eq!(merged.aggregate.counters.play_count, 5);
        assert_eq!(merged.aggregate.counters.completion_count, 2);
        assert_eq!(merged.aggregate.counters.total_watched_seconds, 50.0);
        assert_eq!(merged.aggregate.counters.position_sum, 25.0);
        assert_eq!(merged.aggregate.counters.position_samples, 5);
        assert_eq!(merged.aggregate.first_played_at, 100);
        assert_eq!(merged.aggregate.last_played_at, 900);
        assert_eq!(merged.items.len(), 1);
        assert_eq!(merged.items[0].1.counters.play_count, 5);
        assert_eq!(merged.items[0].1.counters.completion_count, 2);
        assert_eq!(merged.items[0].1.last_position, 5.0);
        assert_eq!(merged.items[0].1.last_event_at, 900);
        assert_eq!(merged.daily[0].plays, 5);
        assert_eq!(merged.daily[0].watched_seconds, 50.0);
        // Inputs are not mutated by the merge.
        assert_eq!(older.aggregate.counters.play_count, 2);
        assert_eq!(newer.aggregate.counters.play_count, 5);
    }

    #[test]
    fn startup_merges_stored_stats_instead_of_overwriting() {
        let mut persister =
            StatsPersister::new(FakeStore::with_stored(snapshot(ITEM, 5, 200, 900)));
        let current = snapshot(ITEM, 2, 100, 300);
        let merged = persister.start(current).unwrap();

        assert_eq!(merged.aggregate.counters.play_count, 5);
        assert_eq!(merged.aggregate.first_played_at, 100);
        assert_eq!(merged.aggregate.last_played_at, 900);
        persister.shutdown().unwrap();
        assert_eq!(persister.store.latest().aggregate.counters.play_count, 5);
    }

    #[test]
    fn corrupt_oversized_and_future_snapshots_are_recovered() {
        let temp = TempDir::new("corrupt");
        let path = temp.path.join(STATS_FILE_NAME);

        let small = FileStatsStore::new(&temp.path, 256);
        fs::write(&path, b"{not json").unwrap();
        assert!(small.load().unwrap().is_none());

        fs::write(&path, vec![b' '; 257]).unwrap();
        assert!(small.load().unwrap().is_none());

        let future = serde_json::to_vec(&StatsSnapshot {
            version: STATS_SCHEMA_VERSION + 1,
            ..StatsSnapshot::default()
        })
        .unwrap();
        fs::write(&path, future).unwrap();
        assert!(small.load().unwrap().is_none());

        // A valid write after corruption replaces the bad file completely.
        let store = FileStatsStore::with_dir(&temp.path);
        store.save(&snapshot(ITEM, 1, 10, 20)).unwrap();
        assert_eq!(store.load().unwrap().unwrap().items.len(), 1);
    }

    #[test]
    fn oversized_snapshot_is_rejected_without_touching_the_file() {
        let temp = TempDir::new("oversized");
        let store = FileStatsStore::new(&temp.path, 128);
        let mut snapshot = snapshot(ITEM, 1, 10, 20);
        snapshot.items = (0..100)
            .map(|index| media(&format!("item-{index}"), 1, 10, 20))
            .collect();
        assert!(store.save(&snapshot).is_err());
        assert!(store.load().unwrap().is_none());
    }

    #[test]
    fn redacts_network_keys_on_save_and_load() {
        let temp = TempDir::new("redaction");
        let store = FileStatsStore::with_dir(&temp.path);
        let url = "https://user:hunter2@secret.example.com/video?token=abc123#frag";
        let original = snapshot(url, 1, 100, 200);

        store.save(&original).unwrap();
        let json = fs::read_to_string(temp.path.join(STATS_FILE_NAME)).unwrap();
        assert!(!json.contains("hunter2"));
        assert!(!json.contains("token=abc123"));
        assert!(!json.contains("secret.example.com"));
        assert!(json.contains("net:"));

        // Even a hostile on-disk key is redacted when read back.
        fs::write(
            temp.path.join(STATS_FILE_NAME),
            serde_json::to_vec(&snapshot(url, 1, 100, 200)).unwrap(),
        )
        .unwrap();
        let loaded = store.load().unwrap().unwrap();
        assert_eq!(loaded.items[0].0, safe_key(url));
        assert!(loaded.items[0].0.starts_with("net:"));
    }

    #[test]
    fn hostile_net_key_is_hashed_on_save_and_load_and_safe_hashes_are_idempotent() {
        let temp = TempDir::new("hostile-net");
        let store = FileStatsStore::with_dir(&temp.path);
        let path = temp.path.join(STATS_FILE_NAME);
        let hostile = "net:https://user:hunter2@secret.example.com/video?token=abc123#frag";
        let clean = safe_key(hostile);

        assert!(clean.starts_with("net:"));
        assert_eq!(clean.len(), "net:".len() + 16);
        assert!(!clean.contains("hunter2"));
        assert!(!clean.contains("secret.example.com"));
        assert_eq!(safe_key(&clean), clean, "an already-safe hash must survive");

        store.save(&snapshot(hostile, 1, 100, 200)).unwrap();
        let json = fs::read_to_string(&path).unwrap();
        for needle in ["hunter2", "token=abc123", "secret.example.com"] {
            assert!(!json.contains(needle), "disk file leaked {needle}");
        }
        assert!(json.contains(&clean));

        // The same hostile key arriving from disk is hashed before it is used.
        fs::write(
            &path,
            serde_json::to_vec(&snapshot(hostile, 1, 100, 200)).unwrap(),
        )
        .unwrap();
        let loaded = store.load().unwrap().unwrap();
        assert_eq!(loaded.items[0].0, clean);
    }

    #[test]
    fn offers_are_throttled_and_shutdown_writes_the_latest() {
        let store = FakeStore::default();
        let mut persister = StatsPersister::with_config(store, FlushConfig { throttle_secs: 10 });

        assert!(persister.offer(snapshot(ITEM, 1, 1, 1), 1_000).unwrap());
        assert_eq!(persister.store.saves(), 1);
        assert!(!persister.offer(snapshot(ITEM, 2, 1, 1_002), 1_002).unwrap());
        assert!(!persister.offer(snapshot(ITEM, 3, 1, 1_005), 1_005).unwrap());
        assert_eq!(persister.store.saves(), 1);

        assert!(persister.offer(snapshot(ITEM, 4, 1, 1_010), 1_010).unwrap());
        assert_eq!(persister.store.saves(), 2);
        assert_eq!(persister.store.latest().items[0].1.counters.play_count, 4);

        assert!(!persister.offer(snapshot(ITEM, 5, 1, 1_011), 1_011).unwrap());
        assert!(persister.shutdown().unwrap());
        assert_eq!(persister.store.saves(), 3);
        assert_eq!(persister.store.latest().items[0].1.counters.play_count, 5);
    }

    #[test]
    fn failed_save_stays_pending_until_retry() {
        let store = FakeStore::default();
        let mut persister = StatsPersister::new(store);
        persister.store.fail_next();

        assert!(persister.offer(snapshot(ITEM, 1, 1, 1), 1_000).is_err());
        assert_eq!(persister.store.saves(), 0);
        // Nothing has been saved yet, so the next offer retries immediately.
        assert!(persister.offer(snapshot(ITEM, 2, 1, 1_001), 1_001).unwrap());
        assert_eq!(persister.store.latest().items[0].1.counters.play_count, 2);
    }
}

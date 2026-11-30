//! UI-free, local-only playback statistics model.
//!
//! Counters are driven by caller-supplied playback events and an injected
//! timestamp; nothing here reads the clock, touches GPUI, opens the database
//! or sends telemetry. Locations are normalised through
//! [`crate::playback_session::QueueItem::safe_key`] before they become map keys,
//! so network URLs are reduced to a redacted hash and never reach the JSON
//! snapshot. Per-media entries and rollup buckets are bounded; lifetime totals
//! live in a separate aggregate so evicting detail never loses history.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::diag;
use crate::playback_session::QueueItem;

const FILE_NAME: &str = "playback-stats.json";
const SCHEMA_VERSION: u32 = 1;
const SECS_PER_DAY: i64 = 86_400;
const SECS_PER_WEEK: i64 = 7 * SECS_PER_DAY;
const MAX_KEY_LEN: usize = 512;
const DEFAULT_MAX_ITEMS: usize = 5000;
const DEFAULT_MAX_BUCKETS: usize = 5000;
const DEFAULT_MAX_DISK_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_COMPLETION_RATIO: f64 = 0.9;

/// A playback progress report. `at` is always caller-supplied unix seconds;
/// `location` may be a raw path or URL and is normalised before it is stored.
#[derive(Debug, Clone, PartialEq)]
pub enum PlaybackEvent {
    /// A play of an item begins (resume position included when known).
    Started {
        location: String,
        position: f64,
        duration: f64,
        at: i64,
    },
    /// Periodic position report; identical repeats are ignored.
    Tick {
        location: String,
        position: f64,
        duration: f64,
        at: i64,
    },
    /// Position saved on pause/stop/close.
    Paused {
        location: String,
        position: f64,
        duration: f64,
        at: i64,
    },
    /// Playback ended, naturally or explicitly.
    Finished {
        location: String,
        position: f64,
        duration: f64,
        at: i64,
    },
}

/// Counters shared by an item and the lifetime aggregate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Counters {
    pub play_count: u64,
    pub completion_count: u64,
    pub total_watched_seconds: f64,
    pub(crate) position_sum: f64,
    pub(crate) position_samples: u64,
}

impl Counters {
    /// Mean of the reported (clamped) positions; zero before the first one.
    pub fn average_position(&self) -> f64 {
        if self.position_samples == 0 {
            0.0
        } else {
            self.position_sum / self.position_samples as f64
        }
    }

    /// Max-per-counter merge used by the persistence adapter on startup.
    pub(crate) fn merge_max(&mut self, other: &Self) {
        self.play_count = self.play_count.max(other.play_count);
        self.completion_count = self.completion_count.max(other.completion_count);
        self.total_watched_seconds = self.total_watched_seconds.max(other.total_watched_seconds);
        self.position_sum = self.position_sum.max(other.position_sum);
        self.position_samples = self.position_samples.max(other.position_samples);
    }
}

/// Statistics for one media item. `first_played_at == 0` means "never".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaStats {
    #[serde(flatten)]
    pub counters: Counters,
    pub first_played_at: i64,
    pub last_played_at: i64,
    /// Last clamped position, used to dedupe and to measure forward progress.
    pub(crate) last_position: f64,
    pub(crate) last_event_at: i64,
}

impl MediaStats {
    /// Max-per-counter merge used by the persistence adapter on startup.
    pub(crate) fn merge_max(&mut self, other: &Self) {
        self.counters.merge_max(&other.counters);
        self.first_played_at = earliest(self.first_played_at, other.first_played_at);
        self.last_played_at = self.last_played_at.max(other.last_played_at);
        self.last_position = self.last_position.max(other.last_position);
        self.last_event_at = self.last_event_at.max(other.last_event_at);
    }
}

pub(crate) fn earliest(a: i64, b: i64) -> i64 {
    match (a, b) {
        (0, value) => value,
        (value, 0) => value,
        (a, b) => a.min(b),
    }
}

/// Lifetime totals; unlike per-item entries these survive LRU eviction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AggregateStats {
    #[serde(flatten)]
    pub counters: Counters,
    pub first_played_at: i64,
    pub last_played_at: i64,
}

/// Owned query result; callers never borrow the model's internal map.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaSummary {
    pub key: String,
    pub play_count: u64,
    pub completion_count: u64,
    pub total_watched_seconds: f64,
    pub average_position: f64,
    pub first_played_at: i64,
    pub last_played_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Bucket {
    /// Start of the bucket in unix seconds (epoch aligned).
    pub start: i64,
    pub plays: u64,
    pub completions: u64,
    pub watched_seconds: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortBy {
    Plays,
    Time,
    Recent,
}

/// Inclusive filter on `last_played_at` for item queries and on bucket starts
/// for rollup queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateRange {
    pub from: i64,
    pub to: i64,
}

impl DateRange {
    pub const ALL: Self = Self {
        from: i64::MIN,
        to: i64::MAX,
    };

    pub fn new(from: i64, to: i64) -> Self {
        Self { from, to }
    }

    pub fn contains(&self, at: i64) -> bool {
        (self.from..=self.to).contains(&at)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StatsConfig {
    pub max_items: usize,
    pub max_buckets: usize,
    pub completion_ratio: f64,
    pub max_disk_bytes: usize,
    /// `None` disables persistence entirely.
    pub dir: Option<std::path::PathBuf>,
}

impl Default for StatsConfig {
    fn default() -> Self {
        Self {
            max_items: DEFAULT_MAX_ITEMS,
            max_buckets: DEFAULT_MAX_BUCKETS,
            completion_ratio: DEFAULT_COMPLETION_RATIO,
            max_disk_bytes: DEFAULT_MAX_DISK_BYTES,
            dir: std::env::var_os("LOCALAPPDATA")
                .map(std::path::PathBuf::from)
                .map(|base| base.join("nova-player")),
        }
    }
}

impl StatsConfig {
    /// Enable persistence in a specific directory (useful for callers/tests).
    pub fn with_dir(dir: impl Into<std::path::PathBuf>) -> Self {
        Self {
            dir: Some(dir.into()),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct StatsFile {
    version: u32,
    aggregate: AggregateStats,
    /// Most-recently-used first; order is rebuilt on load.
    items: Vec<(String, MediaStats)>,
    daily: Vec<Bucket>,
    weekly: Vec<Bucket>,
}

#[derive(Debug)]
pub struct PlaybackStats {
    config: StatsConfig,
    items: HashMap<String, MediaStats>,
    /// Most-recently-used key first; evict from the back.
    order: Vec<String>,
    aggregate: AggregateStats,
    daily: BTreeMap<i64, Bucket>,
    weekly: BTreeMap<i64, Bucket>,
    evictions: u64,
}

impl Default for PlaybackStats {
    fn default() -> Self {
        Self::new(StatsConfig::default())
    }
}

impl PlaybackStats {
    /// Build the model, loading a compatible snapshot when `dir` is configured.
    pub fn new(config: StatsConfig) -> Self {
        let mut model = Self {
            config: StatsConfig {
                max_items: config.max_items.max(1),
                max_buckets: config.max_buckets.max(1),
                completion_ratio: config.completion_ratio.clamp(0.0, 1.0),
                max_disk_bytes: config.max_disk_bytes,
                dir: config.dir,
            },
            items: HashMap::new(),
            order: Vec::new(),
            aggregate: AggregateStats {
                counters: Counters::default(),
                first_played_at: 0,
                last_played_at: 0,
            },
            daily: BTreeMap::new(),
            weekly: BTreeMap::new(),
            evictions: 0,
        };
        if let Some(file) = model.load() {
            model.aggregate = sanitize_aggregate(file.aggregate);
            for (key, stats) in file.items {
                let key = safe_key(&key);
                if key.is_empty() || key.len() > MAX_KEY_LEN {
                    continue;
                }
                if model
                    .items
                    .insert(key.clone(), sanitize_media(stats))
                    .is_none()
                {
                    model.order.push(key);
                }
            }
            for (map, buckets) in [
                (&mut model.daily, file.daily),
                (&mut model.weekly, file.weekly),
            ] {
                for bucket in buckets {
                    if bucket.start >= 0 {
                        map.insert(bucket.start, sanitize_bucket(bucket));
                    }
                }
                while map.len() > model.config.max_buckets {
                    map.pop_first();
                }
            }
        }
        model
    }

    /// Apply one event. Time and progress always come from the event itself.
    pub fn apply(&mut self, event: PlaybackEvent) {
        let (delta, sample, completed, at, plays) = match event {
            PlaybackEvent::Started {
                location,
                position,
                duration,
                at,
            } => {
                let at = at.max(0);
                let baseline = clamp_position(position, duration);
                let key = self.item_mut(&location);
                if key.counters.play_count == 0 {
                    key.first_played_at = at;
                }
                key.counters.play_count += 1;
                key.last_played_at = at;
                key.last_position = baseline;
                key.last_event_at = at;
                (0.0, None, false, at, 1)
            }
            PlaybackEvent::Tick {
                location,
                position,
                duration,
                at,
            }
            | PlaybackEvent::Paused {
                location,
                position,
                duration,
                at,
            } => {
                let at = at.max(0);
                let entry = self.item_mut(&location);
                let (delta, sample) = record_position(entry, position, duration, at);
                entry.last_played_at = entry.last_played_at.max(at);
                (delta, sample, false, at, 0)
            }
            PlaybackEvent::Finished {
                location,
                position,
                duration,
                at,
            } => {
                let at = at.max(0);
                let clamped = clamp_position(position, duration);
                let ratio = self.config.completion_ratio;
                let completed = if duration > 0.0 && valid_f64(clamped) {
                    clamped >= duration * ratio
                } else {
                    clamped > 0.0
                };
                let entry = self.item_mut(&location);
                let (delta, sample) = record_position(entry, position, duration, at);
                entry.last_played_at = entry.last_played_at.max(at);
                if completed {
                    entry.counters.completion_count += 1;
                }
                (delta, sample, completed, at, 0)
            }
        };

        let aggregate = &mut self.aggregate;
        aggregate.counters.total_watched_seconds += delta;
        if let Some(position) = sample {
            aggregate.counters.position_sum += position;
            aggregate.counters.position_samples += 1;
        }
        aggregate.counters.play_count += plays;
        aggregate.counters.completion_count += u64::from(completed);
        if plays > 0 && (aggregate.first_played_at == 0 || at < aggregate.first_played_at) {
            aggregate.first_played_at = at;
        }
        aggregate.last_played_at = aggregate.last_played_at.max(at);

        add_bucket(
            &mut self.daily,
            bucket_start(at, SECS_PER_DAY),
            plays,
            u64::from(completed),
            delta,
            self.config.max_buckets,
        );
        add_bucket(
            &mut self.weekly,
            bucket_start(at, SECS_PER_WEEK),
            plays,
            u64::from(completed),
            delta,
            self.config.max_buckets,
        );
    }

    /// Per-item stats by raw location or already-safe key.
    pub fn get(&self, location: &str) -> Option<&MediaStats> {
        self.items.get(&safe_key(location))
    }

    pub fn aggregate(&self) -> &AggregateStats {
        &self.aggregate
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn evictions(&self) -> u64 {
        self.evictions
    }

    /// Top items under `sort`, filtered to `range` by `last_played_at`.
    pub fn top(&self, sort: SortBy, limit: usize, range: DateRange) -> Vec<MediaSummary> {
        let mut summaries: Vec<MediaSummary> = self
            .items
            .iter()
            .filter(|(_, stats)| range.contains(stats.last_played_at))
            .map(|(key, stats)| MediaSummary {
                key: key.clone(),
                play_count: stats.counters.play_count,
                completion_count: stats.counters.completion_count,
                total_watched_seconds: stats.counters.total_watched_seconds,
                average_position: stats.counters.average_position(),
                first_played_at: stats.first_played_at,
                last_played_at: stats.last_played_at,
            })
            .collect();
        summaries.sort_by(|a, b| match sort {
            SortBy::Plays => b
                .play_count
                .cmp(&a.play_count)
                .then_with(|| b.total_watched_seconds.total_cmp(&a.total_watched_seconds))
                .then_with(|| a.key.cmp(&b.key)),
            SortBy::Time => b
                .total_watched_seconds
                .total_cmp(&a.total_watched_seconds)
                .then_with(|| b.play_count.cmp(&a.play_count))
                .then_with(|| a.key.cmp(&b.key)),
            SortBy::Recent => b
                .last_played_at
                .cmp(&a.last_played_at)
                .then_with(|| a.key.cmp(&b.key)),
        });
        summaries.truncate(limit);
        summaries
    }

    pub fn daily(&self, range: DateRange) -> Vec<Bucket> {
        buckets_in(&self.daily, range)
    }

    pub fn weekly(&self, range: DateRange) -> Vec<Bucket> {
        buckets_in(&self.weekly, range)
    }

    /// Write the snapshot now. No background I/O and no implicit saves.
    pub fn flush(&self) -> io::Result<()> {
        let Some(dir) = &self.config.dir else {
            return Ok(());
        };
        let file = StatsFile {
            version: SCHEMA_VERSION,
            aggregate: self.aggregate.clone(),
            items: self
                .order
                .iter()
                .filter_map(|key| {
                    self.items
                        .get(key)
                        .map(|stats| (safe_key(key), stats.clone()))
                })
                .collect(),
            daily: self.daily.values().copied().collect(),
            weekly: self.weekly.values().copied().collect(),
        };
        let json = serde_json::to_vec(&file)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if json.len() > self.config.max_disk_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "playback stats snapshot exceeds the disk size cap",
            ));
        }
        write_atomic(&dir.join(FILE_NAME), &json)
    }

    fn load(&self) -> Option<StatsFile> {
        let path = self.config.dir.as_ref()?.join(FILE_NAME);
        let Ok(metadata) = fs::metadata(&path) else {
            return None;
        };
        if !metadata.is_file() || metadata.len() as usize > self.config.max_disk_bytes {
            diag::warn("playback stats: snapshot is not a bounded file; ignoring");
            return None;
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                diag::warn(format_args!(
                    "playback stats: could not read snapshot: {error}"
                ));
                return None;
            }
        };
        let file = match serde_json::from_slice::<StatsFile>(&bytes) {
            Ok(file) if file.version == SCHEMA_VERSION => file,
            Ok(_) => {
                diag::warn("playback stats: ignoring snapshot with an unsupported version");
                return None;
            }
            Err(error) => {
                diag::warn(format_args!(
                    "playback stats: ignoring corrupt snapshot: {error}"
                ));
                return None;
            }
        };
        if file.items.len() > self.config.max_items.saturating_mul(2)
            || file.daily.len() > self.config.max_buckets.saturating_mul(2)
            || file.weekly.len() > self.config.max_buckets.saturating_mul(2)
        {
            diag::warn("playback stats: ignoring snapshot with too many entries");
            return None;
        }
        Some(file)
    }

    /// Insert or touch an item, evicting the least-recently-used entry if the
    /// map is full. The returned borrow is the only outstanding borrow.
    fn item_mut(&mut self, location: &str) -> &mut MediaStats {
        let key = safe_key(location);
        if self.items.contains_key(&key) {
            if let Some(position) = self.order.iter().position(|candidate| candidate == &key) {
                let key = self.order.remove(position);
                self.order.insert(0, key);
            }
        } else {
            while self.items.len() >= self.config.max_items && !self.order.is_empty() {
                let lru = self.order.pop().expect("order is not empty");
                if self.items.remove(&lru).is_some() {
                    self.evictions += 1;
                }
            }
            self.items.insert(
                key.clone(),
                MediaStats {
                    counters: Counters::default(),
                    first_played_at: 0,
                    last_played_at: 0,
                    last_position: 0.0,
                    last_event_at: 0,
                },
            );
            self.order.insert(0, key.clone());
        }
        self.items.get_mut(&key).expect("key was inserted")
    }
}

/// Normalise a raw path/URL into a persist-safe key. Network locations become
/// `net:<hash>` of a redacted URL; local paths keep their text, as in Settings.
pub(crate) fn safe_key(location: &str) -> String {
    let key = QueueItem::from_location(location).safe_key();
    if key.len() > MAX_KEY_LEN {
        format!("net:{:016x}", fnv1a(&key))
    } else {
        key
    }
}

fn fnv1a(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in text.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn valid_f64(value: f64) -> bool {
    value.is_finite()
}

fn clamp_position(position: f64, duration: f64) -> f64 {
    let position = if valid_f64(position) {
        position.max(0.0)
    } else {
        0.0
    };
    if valid_f64(duration) && duration > 0.0 {
        position.min(duration)
    } else {
        position
    }
}

/// Record forward progress. A repeated or regressing tick produces no sample
/// and no watched seconds, which is the session-tick dedupe.
fn record_position(
    entry: &mut MediaStats,
    position: f64,
    duration: f64,
    at: i64,
) -> (f64, Option<f64>) {
    let clamped = clamp_position(position, duration);
    // Late events and repeats/no progress are dropped before any counter moves.
    if at < entry.last_event_at {
        return (0.0, None);
    }
    entry.last_event_at = at;
    if clamped <= entry.last_position {
        return (0.0, None);
    }
    let delta = clamped - entry.last_position;
    entry.counters.total_watched_seconds += delta;
    entry.counters.position_sum += clamped;
    entry.counters.position_samples += 1;
    entry.last_position = clamped;
    (delta, Some(clamped))
}

fn bucket_start(at: i64, span: i64) -> i64 {
    at.div_euclid(span) * span
}

fn add_bucket(
    map: &mut BTreeMap<i64, Bucket>,
    start: i64,
    plays: u64,
    completions: u64,
    watched: f64,
    cap: usize,
) {
    let bucket = map.entry(start).or_insert(Bucket {
        start,
        plays: 0,
        completions: 0,
        watched_seconds: 0.0,
    });
    bucket.plays += plays;
    bucket.completions += completions;
    bucket.watched_seconds += watched;
    while map.len() > cap {
        map.pop_first();
    }
}

fn buckets_in(map: &BTreeMap<i64, Bucket>, range: DateRange) -> Vec<Bucket> {
    map.values()
        .filter(|bucket| range.contains(bucket.start))
        .copied()
        .collect()
}

fn sanitize_counters(counters: Counters) -> Counters {
    Counters {
        play_count: counters.play_count,
        completion_count: counters.completion_count,
        total_watched_seconds: if valid_f64(counters.total_watched_seconds) {
            counters.total_watched_seconds.max(0.0)
        } else {
            0.0
        },
        position_sum: if valid_f64(counters.position_sum) {
            counters.position_sum.max(0.0)
        } else {
            0.0
        },
        position_samples: counters.position_samples,
    }
}

pub(crate) fn sanitize_media(stats: MediaStats) -> MediaStats {
    MediaStats {
        counters: sanitize_counters(stats.counters),
        first_played_at: stats.first_played_at.max(0),
        last_played_at: stats.last_played_at.max(0),
        last_position: if valid_f64(stats.last_position) {
            stats.last_position.max(0.0)
        } else {
            0.0
        },
        last_event_at: stats.last_event_at.max(0),
    }
}

pub(crate) fn sanitize_aggregate(stats: AggregateStats) -> AggregateStats {
    AggregateStats {
        counters: sanitize_counters(stats.counters),
        first_played_at: stats.first_played_at.max(0),
        last_played_at: stats.last_played_at.max(0),
    }
}

pub(crate) fn sanitize_bucket(bucket: Bucket) -> Bucket {
    Bucket {
        start: bucket.start,
        plays: bucket.plays,
        completions: bucket.completions,
        watched_seconds: if valid_f64(bucket.watched_seconds) {
            bucket.watched_seconds.max(0.0)
        } else {
            0.0
        },
    }
}

/// `shortcut:` on Windows the final replace removes the old file first, so a
/// crash in that window loses the snapshot (never corrupts it); upgrade to a
/// transactional replace if atomic persistence matters.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, bytes)?;
    match fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(path);
            match fs::rename(&temp, path) {
                Ok(()) => Ok(()),
                Err(_) => {
                    let _ = fs::remove_file(&temp);
                    Err(error)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats() -> PlaybackStats {
        PlaybackStats::new(StatsConfig {
            dir: None,
            ..StatsConfig::default()
        })
    }

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nova-playback-stats-test-{}-{label}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        dir
    }

    const ITEM: &str = "C:\\videos\\a.mkv";

    #[test]
    fn counting_and_aggregate_track_plays_and_watched_seconds() {
        let mut model = stats();
        model.apply(PlaybackEvent::Started {
            location: ITEM.into(),
            position: 0.0,
            duration: 100.0,
            at: 1000,
        });
        model.apply(PlaybackEvent::Paused {
            location: ITEM.into(),
            position: 30.0,
            duration: 100.0,
            at: 1030,
        });
        model.apply(PlaybackEvent::Started {
            location: ITEM.into(),
            position: 0.0,
            duration: 100.0,
            at: 2000,
        });
        model.apply(PlaybackEvent::Tick {
            location: ITEM.into(),
            position: 20.0,
            duration: 100.0,
            at: 2020,
        });

        let item = model.get(ITEM).unwrap();
        assert_eq!(item.counters.play_count, 2);
        assert_eq!(item.first_played_at, 1000);
        assert_eq!(item.last_played_at, 2020);
        assert_eq!(item.counters.total_watched_seconds, 50.0);
        assert!((item.counters.average_position() - 25.0).abs() < f64::EPSILON);
        let aggregate = model.aggregate();
        assert_eq!(aggregate.counters.play_count, 2);
        assert_eq!(aggregate.first_played_at, 1000);
        assert_eq!(aggregate.last_played_at, 2020);
        assert_eq!(aggregate.counters.total_watched_seconds, 50.0);
    }

    #[test]
    fn completion_threshold_counts_only_near_the_end() {
        let mut model = stats();
        for (at, position) in [(1000, 50.0), (2000, 90.0), (3000, 100.0)] {
            model.apply(PlaybackEvent::Started {
                location: ITEM.into(),
                position: 0.0,
                duration: 100.0,
                at,
            });
            model.apply(PlaybackEvent::Finished {
                location: ITEM.into(),
                position,
                duration: 100.0,
                at: at + 1,
            });
        }
        assert_eq!(model.get(ITEM).unwrap().counters.play_count, 3);
        assert_eq!(model.get(ITEM).unwrap().counters.completion_count, 2);
        assert_eq!(model.aggregate().counters.completion_count, 2);

        let mut strict = PlaybackStats::new(StatsConfig {
            completion_ratio: 1.0,
            dir: None,
            ..StatsConfig::default()
        });
        for position in [99.0, 100.0] {
            strict.apply(PlaybackEvent::Finished {
                location: ITEM.into(),
                position,
                duration: 100.0,
                at: 1000,
            });
        }
        assert_eq!(strict.get(ITEM).unwrap().counters.completion_count, 1);
    }

    #[test]
    fn duplicate_ticks_and_out_of_range_positions_are_ignored_or_clamped() {
        let mut model = stats();
        model.apply(PlaybackEvent::Started {
            location: ITEM.into(),
            position: 0.0,
            duration: 100.0,
            at: 1000,
        });
        for at in [1005, 1010, 1015] {
            model.apply(PlaybackEvent::Tick {
                location: ITEM.into(),
                position: 40.0,
                duration: 100.0,
                at,
            });
        }
        assert_eq!(
            model.get(ITEM).unwrap().counters.total_watched_seconds,
            40.0
        );
        model.apply(PlaybackEvent::Tick {
            location: ITEM.into(),
            position: -5.0,
            duration: 100.0,
            at: 1020,
        });
        model.apply(PlaybackEvent::Tick {
            location: ITEM.into(),
            position: 500.0,
            duration: 100.0,
            at: 1025,
        });
        assert_eq!(
            model.get(ITEM).unwrap().counters.total_watched_seconds,
            100.0
        );
        assert!((model.get(ITEM).unwrap().counters.average_position() - 70.0).abs() < f64::EPSILON);
        model.apply(PlaybackEvent::Tick {
            location: ITEM.into(),
            position: 700.0,
            duration: 100.0,
            at: 1030,
        });
        assert_eq!(
            model.get(ITEM).unwrap().counters.total_watched_seconds,
            100.0
        );
    }

    #[test]
    fn daily_and_weekly_rollups_accumulate() {
        let mut model = stats();
        let day = SECS_PER_DAY;
        let week = SECS_PER_WEEK;
        for at in [day + 10, day + 20, day + week + 30] {
            model.apply(PlaybackEvent::Started {
                location: ITEM.into(),
                position: 0.0,
                duration: 100.0,
                at,
            });
            model.apply(PlaybackEvent::Tick {
                location: ITEM.into(),
                position: 10.0,
                duration: 100.0,
                at: at + 5,
            });
        }

        let daily = model.daily(DateRange::ALL);
        assert_eq!(daily.len(), 2);
        assert_eq!(daily[0].start, day);
        assert_eq!(daily[0].plays, 2);
        assert_eq!(daily[0].watched_seconds, 20.0);
        assert_eq!(daily[1].start, day + week);
        let weekly = model.weekly(DateRange::ALL);
        assert_eq!(weekly.len(), 2);
        assert_eq!(weekly[0].plays, 2);
        assert_eq!(weekly[1].plays, 1);
    }

    #[test]
    fn top_n_sorts_by_plays_time_and_recent() {
        let mut model = stats();
        let other = "C:\\videos\\b.mkv";
        for at in [10, 20, 30] {
            model.apply(PlaybackEvent::Started {
                location: ITEM.into(),
                position: 0.0,
                duration: 100.0,
                at,
            });
            model.apply(PlaybackEvent::Tick {
                location: ITEM.into(),
                position: (at as f64) * 2.0,
                duration: 100.0,
                at: at + 1,
            });
        }
        model.apply(PlaybackEvent::Started {
            location: other.into(),
            position: 0.0,
            duration: 200.0,
            at: 40,
        });
        model.apply(PlaybackEvent::Tick {
            location: other.into(),
            position: 90.0,
            duration: 200.0,
            at: 41,
        });
        model.apply(PlaybackEvent::Started {
            location: other.into(),
            position: 0.0,
            duration: 200.0,
            at: 50,
        });
        model.apply(PlaybackEvent::Tick {
            location: other.into(),
            position: 190.0,
            duration: 200.0,
            at: 51,
        });

        assert_eq!(model.top(SortBy::Plays, 5, DateRange::ALL)[0].key, ITEM);
        assert_eq!(model.top(SortBy::Time, 5, DateRange::ALL)[0].key, other);
        assert_eq!(model.top(SortBy::Recent, 5, DateRange::ALL)[0].key, other);
        assert_eq!(model.top(SortBy::Plays, 1, DateRange::ALL).len(), 1);
    }

    #[test]
    fn date_range_filters_items_and_buckets() {
        let mut model = stats();
        model.apply(PlaybackEvent::Started {
            location: ITEM.into(),
            position: 0.0,
            duration: 100.0,
            at: SECS_PER_DAY,
        });
        model.apply(PlaybackEvent::Started {
            location: "C:\\videos\\old.mkv".into(),
            position: 0.0,
            duration: 100.0,
            at: 100,
        });
        let recent = DateRange::new(SECS_PER_DAY, SECS_PER_DAY + SECS_PER_DAY);
        let keys: Vec<_> = model
            .top(SortBy::Recent, 10, recent)
            .into_iter()
            .map(|summary| summary.key)
            .collect();
        assert_eq!(keys, vec![ITEM.to_owned()]);
        assert!(model.daily(recent).iter().all(|b| b.start >= recent.from));
        let old = model.daily(DateRange::new(0, 10));
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].plays, 1);
    }

    #[test]
    fn bounded_map_evicts_least_recently_used() {
        let mut model = PlaybackStats::new(StatsConfig {
            max_items: 2,
            dir: None,
            ..StatsConfig::default()
        });
        model.apply(PlaybackEvent::Started {
            location: "a".into(),
            position: 0.0,
            duration: 10.0,
            at: 1,
        });
        model.apply(PlaybackEvent::Started {
            location: "b".into(),
            position: 0.0,
            duration: 10.0,
            at: 2,
        });
        model.apply(PlaybackEvent::Started {
            location: "a".into(),
            position: 0.0,
            duration: 10.0,
            at: 3,
        });
        model.apply(PlaybackEvent::Started {
            location: "c".into(),
            position: 0.0,
            duration: 10.0,
            at: 4,
        });
        assert_eq!(model.len(), 2);
        assert_eq!(model.evictions(), 1);
        assert!(model.get("a").is_some());
        assert!(model.get("b").is_none());
        assert!(model.get("c").is_some());
        assert_eq!(model.aggregate().counters.play_count, 4);
    }

    #[test]
    fn persistence_redacts_network_keys_and_round_trips() {
        let dir = temp_dir("redaction");
        let url = "https://user:hunter2@secret.example.com/video?token=abc123#frag";
        let mut model = PlaybackStats::new(StatsConfig::with_dir(&dir));
        model.apply(PlaybackEvent::Started {
            location: url.into(),
            position: 0.0,
            duration: 100.0,
            at: 1000,
        });
        model.apply(PlaybackEvent::Finished {
            location: url.into(),
            position: 100.0,
            duration: 100.0,
            at: 1100,
        });
        model.flush().unwrap();

        let json = fs::read_to_string(dir.join(FILE_NAME)).unwrap();
        assert!(!json.contains("hunter2"));
        assert!(!json.contains("token=abc123"));
        assert!(!json.contains("secret.example.com"));
        assert!(json.contains("net:"));
        assert!(json.contains("\"version\":1"));

        let restored = PlaybackStats::new(StatsConfig::with_dir(&dir));
        assert_eq!(restored.get(url).unwrap().counters.play_count, 1);
        assert_eq!(restored.get(url).unwrap().counters.completion_count, 1);
        assert_eq!(restored.aggregate().counters.play_count, 1);
        assert_eq!(restored.aggregate().counters.total_watched_seconds, 100.0);
        assert_eq!(restored.daily(DateRange::ALL).len(), 1);

        let future_json = json.replace("\"version\":1", "\"version\":999");
        assert_ne!(future_json, json);
        fs::write(dir.join(FILE_NAME), future_json).unwrap();
        let future = PlaybackStats::new(StatsConfig::with_dir(&dir));
        assert!(future.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}

//! Bounded cache for `probe::MediaInfo` results.
//!
//! Local files are keyed by a case-normalized path plus mtime and size; remote sources are
//! keyed by a 128-bit hash of the normalized URL and its headers, so neither URLs nor
//! credentials are written to the optional JSON snapshot. Keys are built here; the cache
//! never runs ffprobe itself. Callers wrap their own probe closure with `get_or_probe`.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::diag;
use crate::player::path_key;
use crate::probe::{self, MediaInfo, ProbeError, ProbeErrorKind, SourceProtocol};

const FILE_NAME: &str = "probe-cache.json";
const SCHEMA_VERSION: u32 = 1;
const MAX_DISK_BYTES: u64 = 4 * 1024 * 1024;
const DEFAULT_MAX_ENTRIES: usize = 512;
const DEFAULT_MAX_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const DEFAULT_SAVE_INTERVAL: Duration = Duration::from_secs(10);

/// Cache policy. `dir: None` disables disk persistence entirely.
pub struct CacheConfig {
    pub max_entries: usize,
    pub max_bytes: usize,
    pub ttl: Duration,
    /// Snapshot directory; `<dir>/probe-cache.json` is used when set.
    pub dir: Option<PathBuf>,
    /// Minimum time between automatic snapshot writes. `flush` and `Drop` always
    /// write pending changes, so the final state is not tied to this interval.
    pub save_interval: Duration,
    /// Injectable clock, primarily so TTL and save-timing tests do not need to sleep.
    pub now: Arc<dyn Fn() -> SystemTime + Send + Sync>,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
            max_bytes: DEFAULT_MAX_BYTES,
            ttl: DEFAULT_TTL,
            dir: std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .map(|base| base.join("nova-player")),
            save_interval: DEFAULT_SAVE_INTERVAL,
            now: Arc::new(SystemTime::now),
        }
    }
}

impl CacheConfig {
    /// Enable persistence in a specific directory (useful for callers and tests).
    pub fn with_dir(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: Some(dir.into()),
            ..Self::default()
        }
    }
}

/// Snapshot of cache counters and current size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub insertions: u64,
    pub evictions: u64,
    pub expired: u64,
    pub invalidations: u64,
    pub entries: u64,
    pub bytes: u64,
}

#[derive(Clone)]
struct Entry {
    info: MediaInfo,
    stored_at: SystemTime,
    bytes: usize,
}

#[derive(Default)]
struct State {
    entries: HashMap<String, Entry>,
    /// Most-recently-used key first; evict from the back.
    order: Vec<String>,
    bytes: usize,
    hits: u64,
    misses: u64,
    insertions: u64,
    evictions: u64,
    expired: u64,
    invalidations: u64,
}

struct Flight {
    state: Mutex<Option<Result<MediaInfo, ProbeError>>>,
    cv: Condvar,
}

#[derive(Default)]
struct SaveState {
    dirty: bool,
    last_save: Option<SystemTime>,
}

impl Flight {
    fn new() -> Self {
        Self {
            state: Mutex::new(None),
            cv: Condvar::new(),
        }
    }
}

/// One in-flight probe per key. Followers wait for the leader's result instead of
/// launching a second identical probe.
pub struct ProbeCache {
    config: CacheConfig,
    state: Mutex<State>,
    inflight: Mutex<HashMap<String, Arc<Flight>>>,
    save_lock: Mutex<SaveState>,
}

impl Default for ProbeCache {
    fn default() -> Self {
        Self::new(CacheConfig::default())
    }
}

impl ProbeCache {
    pub fn new(config: CacheConfig) -> Self {
        let mut state = State::default();
        for (key, entry) in load_entries(&config) {
            insert_entry(&mut state, &config, key, entry.info, entry.stored_at);
        }
        Self {
            config,
            state: Mutex::new(state),
            inflight: Mutex::new(HashMap::new()),
            save_lock: Mutex::new(SaveState::default()),
        }
    }

    /// Return a cached result without probing. A key whose entry has expired is dropped.
    pub fn get(&self, path: &Path, headers: &[(String, String)]) -> Option<MediaInfo> {
        let key = cache_key(path, headers);
        self.lookup(&key, (self.config.now)())
    }

    /// Store a result for the current file fingerprint / URL headers.
    pub fn put(&self, path: &Path, headers: &[(String, String)], info: MediaInfo) {
        let key = cache_key(path, headers);
        {
            let mut state = lock(&self.state);
            insert_entry(&mut state, &self.config, key, info, (self.config.now)());
        }
        self.mark_dirty();
    }

    /// Cache-aside helper. The closure runs at most once per key at a time; concurrent
    /// callers share its `MediaInfo` clone or its error.
    pub fn get_or_probe<F>(
        &self,
        path: &Path,
        headers: &[(String, String)],
        probe: F,
    ) -> Result<MediaInfo, ProbeError>
    where
        F: FnOnce() -> Result<MediaInfo, ProbeError>,
    {
        let key = cache_key(path, headers);
        if let Some(info) = self.lookup(&key, (self.config.now)()) {
            return Ok(info);
        }

        let (flight, leader) = {
            let mut inflight = lock(&self.inflight);
            if let Some(existing) = inflight.get(&key) {
                (Arc::clone(existing), false)
            } else {
                let flight = Arc::new(Flight::new());
                inflight.insert(key.clone(), Arc::clone(&flight));
                (flight, true)
            }
        };

        if !leader {
            return wait_for_flight(&flight);
        }

        // A panicking probe must not leave followers blocked forever.
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(probe)).unwrap_or_else(|_| {
                Err(ProbeError {
                    kind: ProbeErrorKind::Io,
                    message: "probe panicked".to_owned(),
                })
            });
        if let Ok(info) = &result {
            let mut state = lock(&self.state);
            insert_entry(
                &mut state,
                &self.config,
                key.clone(),
                info.clone(),
                (self.config.now)(),
            );
        }
        // Publish only after the cache holds the result, so late callers hit instead
        // of starting a second probe.
        {
            let mut pending = lock(&flight.state);
            *pending = Some(result.clone());
            flight.cv.notify_all();
        }
        lock(&self.inflight).remove(&key);
        if result.is_ok() {
            self.mark_dirty();
        }
        result
    }

    /// Drop every fingerprint cached for this source (all mtime/size variants).
    /// Returns the number of removed entries.
    pub fn invalidate_path(&self, path: &Path, headers: &[(String, String)]) -> usize {
        let prefix = format!("{}\0", describe_source(path, headers).identity);
        let mut state = lock(&self.state);
        let keys: Vec<String> = state
            .order
            .iter()
            .filter(|key| key.starts_with(&prefix))
            .cloned()
            .collect();
        let removed = keys.iter().map(|key| remove_entry(&mut state, key)).sum();
        state.invalidations += removed as u64;
        drop(state);
        self.mark_dirty();
        removed
    }

    /// Drop everything. Returns the number of removed entries.
    pub fn invalidate_all(&self) -> usize {
        let mut state = lock(&self.state);
        let removed = state.entries.len();
        state.entries.clear();
        state.order.clear();
        state.bytes = 0;
        state.invalidations += removed as u64;
        drop(state);
        self.mark_dirty();
        removed
    }

    /// Remove expired entries. Returns the number removed.
    pub fn prune(&self) -> usize {
        let now = (self.config.now)();
        let mut state = lock(&self.state);
        let keys: Vec<String> = state
            .order
            .iter()
            .filter(|key| {
                state
                    .entries
                    .get(*key)
                    .is_some_and(|entry| is_expired(entry.stored_at, now, self.config.ttl))
            })
            .cloned()
            .collect();
        let removed = keys
            .iter()
            .map(|key| {
                state.expired += 1;
                remove_entry(&mut state, key)
            })
            .sum();
        drop(state);
        self.mark_dirty();
        removed
    }

    pub fn stats(&self) -> CacheStats {
        let state = lock(&self.state);
        CacheStats {
            hits: state.hits,
            misses: state.misses,
            insertions: state.insertions,
            evictions: state.evictions,
            expired: state.expired,
            invalidations: state.invalidations,
            entries: state.entries.len() as u64,
            bytes: state.bytes as u64,
        }
    }

    /// Write the current snapshot now, even if the automatic interval has not elapsed.
    pub fn flush(&self) {
        let now = (self.config.now)();
        let mut save = lock(&self.save_lock);
        if save.dirty {
            self.write_snapshot(&mut save, now);
        }
    }

    fn lookup(&self, key: &str, now: SystemTime) -> Option<MediaInfo> {
        let mut state = lock(&self.state);
        let expired = state
            .entries
            .get(key)
            .is_some_and(|entry| is_expired(entry.stored_at, now, self.config.ttl));
        if expired {
            state.expired += 1;
            remove_entry(&mut state, key);
            state.misses += 1;
            return None;
        }
        let info = state.entries.get(key).map(|entry| entry.info.clone());
        if info.is_some() {
            touch(&mut state.order, key);
            state.hits += 1;
        } else {
            state.misses += 1;
        }
        info
    }

    /// Record a pending change and write only when the save interval has elapsed,
    /// so a burst of inserts coalesces into a single snapshot.
    fn mark_dirty(&self) {
        let now = (self.config.now)();
        let mut save = lock(&self.save_lock);
        save.dirty = true;
        let due = match save.last_save {
            Some(last) => now.duration_since(last).unwrap_or_default() >= self.config.save_interval,
            None => true,
        };
        if due {
            self.write_snapshot(&mut save, now);
        }
    }

    fn write_snapshot(&self, save: &mut SaveState, now: SystemTime) {
        // Rate-limit attempts as well as successes; a failed write stays dirty so
        // `flush` or `Drop` can retry without waiting for another mutation.
        save.last_save = Some(now);
        let Some(dir) = &self.config.dir else {
            save.dirty = false;
            return;
        };
        let snapshot: Vec<(String, u64, MediaInfo)> = {
            let state = lock(&self.state);
            state
                .order
                .iter()
                .filter_map(|key| {
                    state
                        .entries
                        .get(key)
                        .map(|entry| (key.clone(), to_millis(entry.stored_at), entry.info.clone()))
                })
                .collect()
        };
        let file = CacheFile {
            version: SCHEMA_VERSION,
            entries: snapshot
                .into_iter()
                .map(|(key, stored_at_ms, info)| FileEntry {
                    key,
                    stored_at_ms,
                    info,
                })
                .collect(),
        };
        let Ok(json) = serde_json::to_vec(&file) else {
            diag::warn("probe cache: could not serialize snapshot");
            return;
        };
        if json.len() as u64 > MAX_DISK_BYTES {
            diag::warn("probe cache: snapshot exceeded the disk size cap; not saving");
            return;
        }
        if let Err(error) = write_atomic(&dir.join(FILE_NAME), &json) {
            diag::warn(format_args!(
                "probe cache: could not save snapshot: {error}"
            ));
            return;
        }
        save.dirty = false;
    }
}

impl Drop for ProbeCache {
    fn drop(&mut self) {
        self.flush();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn wait_for_flight(flight: &Flight) -> Result<MediaInfo, ProbeError> {
    let mut pending = lock(&flight.state);
    while pending.is_none() {
        pending = flight.cv.wait(pending).unwrap_or_else(|e| e.into_inner());
    }
    match pending.as_ref() {
        Some(Ok(info)) => Ok(info.clone()),
        Some(Err(error)) => Err(error.clone()),
        None => Err(ProbeError {
            kind: ProbeErrorKind::Io,
            message: "probe did not produce a result".to_owned(),
        }),
    }
}

fn is_expired(stored_at: SystemTime, now: SystemTime, ttl: Duration) -> bool {
    now.duration_since(stored_at)
        .is_ok_and(|age| age >= ttl || ttl.is_zero())
}

fn touch(order: &mut Vec<String>, key: &str) {
    if let Some(index) = order.iter().position(|candidate| candidate == key) {
        let entry = order.remove(index);
        order.insert(0, entry);
    }
}

fn remove_entry(state: &mut State, key: &str) -> usize {
    if let Some(entry) = state.entries.remove(key) {
        state.bytes = state.bytes.saturating_sub(entry.bytes);
        state.order.retain(|candidate| candidate != key);
        1
    } else {
        0
    }
}

fn insert_entry(
    state: &mut State,
    config: &CacheConfig,
    key: String,
    info: MediaInfo,
    stored_at: SystemTime,
) {
    let bytes = estimate_bytes(&key, &info);
    if bytes > config.max_bytes {
        return;
    }
    remove_entry(state, &key);
    state.entries.insert(
        key.clone(),
        Entry {
            info,
            stored_at,
            bytes,
        },
    );
    state.order.insert(0, key);
    state.bytes += bytes;
    state.insertions += 1;
    while state.entries.len() > config.max_entries || state.bytes > config.max_bytes {
        let Some(oldest) = state.order.pop() else {
            break;
        };
        remove_entry(state, &oldest);
        state.evictions += 1;
    }
}

fn estimate_bytes(key: &str, info: &MediaInfo) -> usize {
    let mut bytes = size_of::<MediaInfo>()
        + key.len()
        + info.video_codec.len()
        + info.audio_codec.len()
        + info.title.as_ref().map_or(0, String::len);
    for track in &info.audio_tracks {
        bytes += size_of::<TrackSize>()
            + track.codec.len()
            + optional_len(&track.language)
            + optional_len(&track.title);
    }
    for track in &info.subtitle_tracks {
        bytes += size_of::<TrackSize>()
            + track.codec.len()
            + optional_len(&track.language)
            + optional_len(&track.title);
    }
    for chapter in &info.chapters {
        bytes += size_of::<ChapterSize>() + optional_len(&chapter.title);
    }
    bytes
}

// `TrackInfo` and `ChapterInfo` are re-exported through `probe`; use their real sizes via
// these aliases so the estimate stays tied to the types themselves.
type TrackSize = probe::TrackInfo;
type ChapterSize = probe::ChapterInfo;

fn optional_len(value: &Option<String>) -> usize {
    value.as_ref().map_or(0, String::len)
}

struct SourceDescriptor {
    identity: String,
    fingerprint: String,
}

fn cache_key(path: &Path, headers: &[(String, String)]) -> String {
    let source = describe_source(path, headers);
    format!("{}\0{}", source.identity, source.fingerprint)
}

/// Stable identity plus a freshness fingerprint. Local paths are normalized the same way
/// as the probe itself; UNC shares that branch. Remote URLs are reduced to a hash, with
/// headers mixed in so a different Authorization value cannot reuse another result.
fn describe_source(path: &Path, headers: &[(String, String)]) -> SourceDescriptor {
    let protocol = probe::classify_source(path);
    let normalized = probe::normalize_source(path).ok();
    if matches!(protocol, SourceProtocol::Local | SourceProtocol::Unc) {
        let source_path = normalized
            .as_ref()
            .map(|source| source.path.clone())
            .unwrap_or_else(|| path.to_path_buf());
        let identity = format!("local:{}", path_key(&source_path).replace('\0', "/"));
        let metadata = fs::metadata(&source_path).ok();
        let modified = metadata
            .as_ref()
            .and_then(|meta| meta.modified().ok())
            .unwrap_or(UNIX_EPOCH);
        let size = metadata.map_or(0, |meta| meta.len());
        return SourceDescriptor {
            identity,
            fingerprint: format!("{}:{}", to_nanos(modified), size),
        };
    }
    let url = normalized
        .as_ref()
        .map(|source| source.path.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    let (high, low) = hash_remote(protocol, &url, headers);
    SourceDescriptor {
        identity: format!("remote:{high:016x}{low:016x}"),
        fingerprint: String::new(),
    }
}

fn hash_remote(protocol: SourceProtocol, url: &str, headers: &[(String, String)]) -> (u64, u64) {
    let mut high = 0xcbf2_9ce4_8422_2325u64;
    let mut low = 0x9ae1_6a3b_2f90_404fu64;
    mix(&mut high, &mut low, b"nova-probe-cache:v1\0");
    mix(&mut high, &mut low, format!("{protocol:?}\0").as_bytes());
    mix(&mut high, &mut low, url.as_bytes());
    for (name, value) in headers {
        mix(&mut high, &mut low, name.as_bytes());
        mix(&mut high, &mut low, b"\0");
        mix(&mut high, &mut low, value.as_bytes());
        mix(&mut high, &mut low, b"\0");
    }
    (high, low)
}

fn mix(high: &mut u64, low: &mut u64, bytes: &[u8]) {
    for &byte in bytes {
        *high = (*high ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        *low = (*low ^ u64::from(byte))
            .wrapping_mul(0x0100_0000_01b3)
            .rotate_left(7)
            .wrapping_add(*high);
    }
    *high = (*high ^ 0xff).wrapping_mul(0x0100_0000_01b3);
    *low = (*low ^ 0xff).wrapping_mul(0x0100_0000_01b3);
}

#[derive(Serialize, Deserialize)]
struct CacheFile {
    version: u32,
    entries: Vec<FileEntry>,
}

#[derive(Serialize, Deserialize)]
struct FileEntry {
    key: String,
    stored_at_ms: u64,
    info: MediaInfo,
}

fn to_nanos(time: SystemTime) -> u128 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

fn to_millis(time: SystemTime) -> u64 {
    to_nanos(time).div_euclid(1_000_000) as u64
}

fn from_millis(millis: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(millis)
}

/// Corrupt, stale-version and oversized snapshots are ignored rather than fatal.
fn load_entries(config: &CacheConfig) -> Vec<(String, Entry)> {
    let Some(dir) = &config.dir else {
        return Vec::new();
    };
    let path = dir.join(FILE_NAME);
    let metadata = match fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_DISK_BYTES => metadata,
        Ok(_) => {
            diag::warn("probe cache: snapshot exceeds the disk size cap; ignoring");
            return Vec::new();
        }
        Err(_) => return Vec::new(),
    };
    let Ok(bytes) = fs::read(&path) else {
        return Vec::new();
    };
    let Ok(file) = serde_json::from_slice::<CacheFile>(&bytes) else {
        diag::warn(format_args!(
            "probe cache: ignoring corrupt snapshot ({} bytes)",
            metadata.len()
        ));
        return Vec::new();
    };
    if file.version != SCHEMA_VERSION || file.entries.len() > config.max_entries.saturating_mul(4) {
        diag::warn("probe cache: ignoring snapshot with an unsupported schema or entry count");
        return Vec::new();
    }
    file.entries
        .into_iter()
        .map(|entry| {
            let bytes = estimate_bytes(&entry.key, &entry.info);
            (
                entry.key,
                Entry {
                    info: entry.info,
                    stored_at: from_millis(entry.stored_at_ms),
                    bytes,
                },
            )
        })
        .collect()
}

/// Write to a sibling temp file before replacing the snapshot. `shortcut:` on Windows the
/// final replace removes the old file first, so a crash in that window loses the snapshot
/// (never corrupts it); upgrade to a transactional replace if atomic persistence matters.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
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
    use std::fs::File;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;
    use std::thread;

    fn base_time() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nova-probe-cache-test-{}-{label}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    fn test_file(dir: &Path, name: &str, contents: &[u8]) -> PathBuf {
        let _ = fs::create_dir_all(dir);
        let path = dir.join(name);
        let mut file = File::create(&path).expect("create test file");
        file.write_all(contents).expect("write test file");
        path
    }

    fn info(title: &str) -> MediaInfo {
        MediaInfo {
            duration: 42.0,
            width: 1920,
            height: 1080,
            video_codec: "h264".to_owned(),
            has_video: true,
            title: Some(title.to_owned()),
            ..MediaInfo::default()
        }
    }

    fn clock() -> (
        Arc<dyn Fn() -> SystemTime + Send + Sync>,
        Arc<Mutex<SystemTime>>,
    ) {
        let current = Arc::new(Mutex::new(base_time()));
        let handle = Arc::clone(&current);
        let clock = move || *lock(&current);
        (Arc::new(clock), handle)
    }

    fn config(dir: Option<PathBuf>, now: Arc<dyn Fn() -> SystemTime + Send + Sync>) -> CacheConfig {
        CacheConfig {
            max_entries: 16,
            max_bytes: 64 * 1024,
            ttl: Duration::from_secs(60),
            dir,
            save_interval: Duration::from_secs(60),
            now,
        }
    }

    fn read_snapshot(path: &Path) -> Vec<FileEntry> {
        let bytes = fs::read(path).expect("snapshot exists");
        serde_json::from_slice::<CacheFile>(&bytes)
            .expect("valid snapshot")
            .entries
    }

    #[test]
    fn hit_and_miss_return_clones_and_count_accesses() {
        let dir = temp_dir("hit-miss");
        let path = test_file(&dir, "movie.mp4", b"video");
        let (now, _) = clock();
        let cache = ProbeCache::new(config(None, now));
        assert!(cache.get(&path, &[]).is_none());

        let stored = info("Movie");
        cache.put(&path, &[], stored.clone());
        let mut found = cache.get(&path, &[]).expect("cached info");
        assert_eq!(found.title, stored.title);
        found.title.as_mut().unwrap().push_str("-mutated");
        assert_eq!(
            cache.get(&path, &[]).unwrap().title.as_deref(),
            Some("Movie")
        );
        assert_eq!(cache.stats().hits, 2);
        assert_eq!(cache.stats().misses, 1);
        assert_eq!(cache.stats().entries, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mtime_and_size_changes_invalidate_the_key() {
        let dir = temp_dir("fingerprint");
        let path = test_file(&dir, "movie.mp4", b"video");
        let original = fs::metadata(&path).unwrap().modified().unwrap();
        let (now, _) = clock();
        let cache = ProbeCache::new(config(None, now));
        cache.put(&path, &[], info("old"));

        let file = File::options().write(true).open(&path).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(original + Duration::from_secs(10)))
            .unwrap();
        drop(file);
        assert!(
            cache.get(&path, &[]).is_none(),
            "mtime change must invalidate"
        );

        cache.put(&path, &[], info("new-time"));
        let mut file = File::create(&path).unwrap();
        file.write_all(b"much longer video data").unwrap();
        file.set_times(fs::FileTimes::new().set_modified(original + Duration::from_secs(10)))
            .unwrap();
        drop(file);
        assert!(
            cache.get(&path, &[]).is_none(),
            "size change must invalidate"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ttl_expiry_and_prune_remove_stale_entries() {
        let dir = temp_dir("ttl");
        let first = test_file(&dir, "a.mp4", b"a");
        let second = test_file(&dir, "b.mp4", b"b");
        let (now, handle) = clock();
        let cache = ProbeCache::new(config(None, now));
        cache.put(&first, &[], info("a"));
        cache.put(&second, &[], info("b"));
        assert_eq!(cache.stats().entries, 2);

        *lock(&handle) = base_time() + Duration::from_secs(61);
        assert!(cache.get(&first, &[]).is_none());
        assert_eq!(cache.stats().expired, 1);
        assert_eq!(cache.prune(), 1);
        assert_eq!(cache.stats().entries, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lru_eviction_drops_the_least_recently_used_key() {
        let dir = temp_dir("lru");
        let a = test_file(&dir, "a.mp4", b"a");
        let b = test_file(&dir, "b.mp4", b"b");
        let c = test_file(&dir, "c.mp4", b"c");
        let (now, _) = clock();
        let mut policy = config(None, now);
        policy.max_entries = 2;
        let cache = ProbeCache::new(policy);
        cache.put(&a, &[], info("a"));
        cache.put(&b, &[], info("b"));
        assert!(cache.get(&a, &[]).is_some());
        cache.put(&c, &[], info("c"));

        assert!(cache.get(&b, &[]).is_none());
        assert!(cache.get(&a, &[]).is_some());
        assert!(cache.get(&c, &[]).is_some());
        assert_eq!(cache.stats().evictions, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn byte_cap_evicts_before_exceeding_the_budget() {
        let dir = temp_dir("bytes");
        let a = test_file(&dir, "a.mp4", b"a");
        let b = test_file(&dir, "b.mp4", b"b");
        let (now, _) = clock();
        let key_a = cache_key(&a, &[]);
        let budget = estimate_bytes(&key_a, &info("a"));
        let mut policy = config(None, now);
        policy.max_bytes = budget + 1;
        let cache = ProbeCache::new(policy);

        cache.put(&a, &[], info("a"));
        assert_eq!(cache.stats().entries, 1);
        cache.put(&b, &[], info("b"));
        assert!(cache.stats().bytes as usize <= budget + 1);
        assert!(cache.get(&a, &[]).is_none());
        assert!(cache.get(&b, &[]).is_some());
        assert_eq!(cache.stats().evictions, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn many_inserts_coalesce_into_one_snapshot() {
        let dir = temp_dir("debounce");
        let cache_dir = dir.join("cache");
        let snapshot = cache_dir.join(FILE_NAME);
        let (now, handle) = clock();
        let mut policy = config(Some(cache_dir), now);
        policy.max_entries = 64;
        let cache = ProbeCache::new(policy);
        for index in 0..20 {
            let path = test_file(&dir, &format!("movie-{index}.mp4"), b"video");
            cache.put(&path, &[], info(&format!("title-{index}")));
        }
        // The first insert writes; later inserts inside the interval stay dirty.
        let saved = read_snapshot(&snapshot);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].info.title.as_deref(), Some("title-0"));

        *lock(&handle) = base_time() + Duration::from_secs(60);
        let late = test_file(&dir, "movie-20.mp4", b"video");
        cache.put(&late, &[], info("title-20"));
        assert_eq!(read_snapshot(&snapshot).len(), 21);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn flush_persists_latest_entries() {
        let dir = temp_dir("flush-latest");
        let cache_dir = dir.join("cache");
        let snapshot = cache_dir.join(FILE_NAME);
        let first = test_file(&dir, "a.mp4", b"a");
        let second = test_file(&dir, "b.mp4", b"b");
        let (now, _) = clock();
        let cache = ProbeCache::new(config(Some(cache_dir), now));
        cache.put(&first, &[], info("first"));
        cache.put(&second, &[], info("second"));
        assert_eq!(read_snapshot(&snapshot).len(), 1);

        cache.flush();
        let saved = read_snapshot(&snapshot);
        assert_eq!(saved.len(), 2);
        assert!(saved
            .iter()
            .any(|entry| entry.info.title.as_deref() == Some("second")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_persists_pending_entries() {
        let dir = temp_dir("drop-pending");
        let cache_dir = dir.join("cache");
        let snapshot = cache_dir.join(FILE_NAME);
        let first = test_file(&dir, "a.mp4", b"a");
        let second = test_file(&dir, "b.mp4", b"b");
        let (now, _) = clock();
        let cache = ProbeCache::new(config(Some(cache_dir.clone()), now.clone()));
        cache.put(&first, &[], info("first"));
        cache.put(&second, &[], info("second"));
        assert_eq!(read_snapshot(&snapshot).len(), 1);

        drop(cache);
        assert_eq!(read_snapshot(&snapshot).len(), 2);
        let restored = ProbeCache::new(config(Some(cache_dir), now));
        assert_eq!(restored.stats().entries, 2);
        assert_eq!(
            restored.get(&second, &[]).unwrap().title.as_deref(),
            Some("second")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_roundtrips_between_cache_instances() {
        let dir = temp_dir("roundtrip");
        let path = test_file(&dir.join("cache"), "movie.mp4", b"video");
        let snapshot = dir.join("snapshot");
        let (now, _) = clock();
        let cache = ProbeCache::new(config(Some(snapshot.clone()), now.clone()));
        let original = info("Persisted");
        cache.put(&path, &[], original.clone());
        cache.flush();
        drop(cache);

        let restored = ProbeCache::new(config(Some(snapshot), now));
        let found = restored.get(&path, &[]).expect("restored info");
        assert_eq!(found.title, original.title);
        assert_eq!(found.duration, original.duration);
        assert_eq!(restored.stats().entries, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_and_oversized_snapshots_are_ignored() {
        let dir = temp_dir("corrupt");
        let snapshot = dir.join("probe-cache.json");
        fs::write(&snapshot, b"not json").unwrap();
        let (now, _) = clock();
        assert_eq!(
            ProbeCache::new(config(Some(dir.clone()), now.clone()))
                .stats()
                .entries,
            0
        );

        fs::write(&snapshot, vec![b'x'; MAX_DISK_BYTES as usize + 1]).unwrap();
        assert_eq!(
            ProbeCache::new(config(Some(dir.clone()), now.clone()))
                .stats()
                .entries,
            0
        );

        fs::write(&snapshot, r#"{"version":99,"entries":[]}"#).unwrap();
        assert_eq!(
            ProbeCache::new(config(Some(dir.clone()), now))
                .stats()
                .entries,
            0
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_keys_hash_urls_and_headers_without_leaking_secrets() {
        let dir = temp_dir("remote");
        let headers = vec![("Authorization".to_owned(), "Bearer topsecret".to_owned())];
        let url = Path::new("https://user:secret@example.test/a.mp4?token=s3cr3t");
        let other_url = Path::new("https://user:secret@example.test/b.mp4?token=s3cr3t");
        let other_headers = vec![("Authorization".to_owned(), "Bearer different".to_owned())];

        assert_ne!(
            describe_source(url, &headers).identity,
            describe_source(other_url, &headers).identity
        );
        assert_ne!(
            describe_source(url, &headers).identity,
            describe_source(url, &other_headers).identity
        );
        let (now, _) = clock();
        let snapshot = dir.join("probe-cache.json");
        let cache = ProbeCache::new(config(Some(dir.clone()), now));
        cache.put(url, &headers, info("remote"));
        cache.flush();
        let text = fs::read_to_string(&snapshot).unwrap();
        for secret in ["secret", "s3cr3t", "topsecret"] {
            assert!(!text.contains(secret), "snapshot leaked {secret}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_callers_share_one_in_flight_probe() {
        let dir = temp_dir("dedupe");
        let path = test_file(&dir, "movie.mp4", b"video");
        let (now, _) = clock();
        let cache = Arc::new(ProbeCache::new(config(None, now)));
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let cache = Arc::clone(&cache);
                let path = path.clone();
                let calls = Arc::clone(&calls);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    cache
                        .get_or_probe(&path, &[], || {
                            calls.fetch_add(1, Ordering::SeqCst);
                            thread::sleep(Duration::from_millis(50));
                            Ok(info("probed"))
                        })
                        .expect("probe succeeds")
                })
            })
            .collect();
        for thread in threads {
            assert_eq!(thread.join().unwrap().title.as_deref(), Some("probed"));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(cache.stats().misses >= 1);
        assert_eq!(cache.stats().entries, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalidation_drops_all_fingerprints_and_can_clear_everything() {
        let dir = temp_dir("invalidate");
        let path = test_file(&dir, "movie.mp4", b"video");
        let (now, _) = clock();
        let cache = ProbeCache::new(config(None, now));
        cache.put(&path, &[], info("one"));
        let file = File::options().write(true).open(&path).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(
            fs::metadata(&path).unwrap().modified().unwrap() + Duration::from_secs(5),
        ))
        .unwrap();
        drop(file);
        cache.put(&path, &[], info("two"));
        assert_eq!(cache.stats().entries, 2);
        assert_eq!(cache.invalidate_path(&path, &[]), 2);
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(cache.invalidate_all(), 0);
        assert_eq!(cache.stats().invalidations, 2);
        let _ = fs::remove_dir_all(&dir);
    }
}

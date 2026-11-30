//! UI-, process- and network-free cache for resolved yt-dlp streams.
//!
//! Keys are either `provider + video id` or a stable hash of a normalized URL,
//! plus the selected height/codec. The cache never runs yt-dlp or opens a
//! socket: callers supply the resolved value. Only display metadata and the
//! stream URL live in memory; the JSON snapshot stores display metadata and a
//! safe key only, so a restored entry shows "re-resolve needed" instead of a
//! stale, secret-bearing URL.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::diag;
use crate::ytdlp;

const FILE_NAME: &str = "ytdlp-cache.json";
const SCHEMA_VERSION: u32 = 1;
const MAX_DISK_BYTES: u64 = 2 * 1024 * 1024;
const MAX_KEY_LEN: usize = 512;
const MAX_FORMATS: usize = 64;
const MAX_IDENTITY_LEN: usize = 128;
const MAX_CODEC_LEN: usize = 64;
const DEFAULT_MAX_ENTRIES: usize = 256;
const DEFAULT_MAX_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const SUPERSEDED: &str = "resolve was superseded by a newer request";

/// Cache policy. `dir: None` disables disk persistence entirely.
pub struct CacheConfig {
    pub max_entries: usize,
    pub max_bytes: usize,
    pub ttl: Duration,
    /// Snapshot directory; `<dir>/ytdlp-cache.json` is used when set.
    pub dir: Option<PathBuf>,
    /// Injectable clock, primarily so TTL tests do not need to sleep.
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

/// Identity of one resolved stream. `identity` is provider + video id when the
/// extractor supplies both, otherwise a hash of the already-normalized URL;
/// `variant` separates height/codec choices for the same video.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResolveKey {
    identity: String,
    variant: String,
}

impl ResolveKey {
    /// Preferred key: the extractor's provider and video id, never a query URL.
    pub fn for_video(provider: &str, video_id: &str, height: Option<u32>, codec: &str) -> Self {
        Self {
            identity: format!("video:{}:{}", clean_id(provider), clean_id(video_id)),
            variant: variant(height, codec),
        }
    }

    /// Fallback for sources without an id: hash the already-normalized URL.
    pub fn for_url(normalized_url: &str, height: Option<u32>, codec: &str) -> Self {
        let (high, low) = hash_url(normalized_url);
        Self {
            identity: format!("url:{high:016x}{low:016x}"),
            variant: variant(height, codec),
        }
    }

    fn storage(&self) -> String {
        format!("{}\0{}", self.identity, self.variant)
    }
}

fn clean_id(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        .take(MAX_IDENTITY_LEN)
        .collect()
}

fn variant(height: Option<u32>, codec: &str) -> String {
    let codec: String = codec
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '+'))
        .take(MAX_CODEC_LEN)
        .collect();
    let height = height.map_or_else(|| "audio".to_owned(), |height| height.to_string());
    format!("{height}:{codec}")
}

fn hash_url(url: &str) -> (u64, u64) {
    let mut high = 0xcbf2_9ce4_8422_2325u64;
    let mut low = 0x9ae1_6a3b_2f90_404fu64;
    mix(&mut high, &mut low, b"nova-ytdlp-cache:v1\0");
    mix(&mut high, &mut low, url.as_bytes());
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

/// Display details for one format in the resolved metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FormatInfo {
    pub height: Option<u32>,
    pub codec: String,
    pub fps: Option<f64>,
    pub size: Option<u64>,
}

/// Everything the caller may show for a cached stream. Contains no URL or header.
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayInfo {
    pub title: String,
    pub duration: Option<f64>,
    pub uploader: Option<String>,
    pub formats: Vec<FormatInfo>,
    pub chosen: FormatInfo,
    pub resolved_at: SystemTime,
    pub expires_at: SystemTime,
    /// Restored from disk: metadata is useful, but playback needs a re-resolve.
    pub needs_resolve: bool,
}

/// A freshly resolved value supplied by the caller. `put` assigns cache timestamps.
#[derive(Clone, PartialEq)]
pub struct ResolvedStreamInfo {
    pub title: String,
    pub duration: Option<f64>,
    pub uploader: Option<String>,
    pub formats: Vec<FormatInfo>,
    pub chosen: FormatInfo,
    /// In-memory only. Never serialized or shown in Debug.
    pub stream_url: String,
    pub resolved_at: SystemTime,
    pub expires_at: SystemTime,
    /// Restored from disk: display metadata is available, playback is not.
    pub needs_resolve: bool,
}

impl ResolvedStreamInfo {
    pub fn new(
        title: String,
        duration: Option<f64>,
        uploader: Option<String>,
        formats: Vec<FormatInfo>,
        chosen: FormatInfo,
        stream_url: String,
    ) -> Self {
        Self {
            title,
            duration,
            uploader,
            formats,
            chosen,
            stream_url,
            resolved_at: UNIX_EPOCH,
            expires_at: UNIX_EPOCH,
            needs_resolve: false,
        }
    }

    pub fn display(&self) -> DisplayInfo {
        DisplayInfo {
            title: self.title.clone(),
            duration: self.duration,
            uploader: self.uploader.clone(),
            formats: self.formats.clone(),
            chosen: self.chosen.clone(),
            resolved_at: self.resolved_at,
            expires_at: self.expires_at,
            needs_resolve: self.needs_resolve,
        }
    }
}

impl fmt::Debug for ResolvedStreamInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedStreamInfo")
            .field("title", &self.title)
            .field("duration", &self.duration)
            .field("uploader", &self.uploader)
            .field("formats", &self.formats)
            .field("chosen", &self.chosen)
            .field("stream_url", &ytdlp::redacted_url(&self.stream_url))
            .field("resolved_at", &self.resolved_at)
            .field("expires_at", &self.expires_at)
            .field("needs_resolve", &self.needs_resolve)
            .finish()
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
    pub entries: u64,
    pub bytes: u64,
}

#[derive(Clone)]
struct Entry {
    stream: ResolvedStreamInfo,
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
}

/// Ordering token for explicit resolves. A result from anything but the latest
/// request for a key is dropped, so a late worker cannot replace newer input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequestId(u64);

type ResolveResult = Result<ResolvedStreamInfo, String>;

/// One in-flight resolve per key. Followers wait for the leader's result.
struct Flight {
    id: RequestId,
    state: Mutex<Option<ResolveResult>>,
    cv: Condvar,
}

impl Flight {
    fn new(id: RequestId) -> Self {
        Self {
            id,
            state: Mutex::new(None),
            cv: Condvar::new(),
        }
    }
}

pub struct YtdlpCache {
    config: CacheConfig,
    state: Mutex<State>,
    inflight: Mutex<HashMap<String, Arc<Flight>>>,
    save_lock: Mutex<()>,
    next_id: AtomicU64,
}

impl Default for YtdlpCache {
    fn default() -> Self {
        Self::new(CacheConfig::default())
    }
}

impl YtdlpCache {
    pub fn new(config: CacheConfig) -> Self {
        let mut state = State::default();
        for (key, stream) in load_entries(&config) {
            insert_entry(&mut state, &config, key, stream);
        }
        Self {
            config,
            state: Mutex::new(state),
            inflight: Mutex::new(HashMap::new()),
            save_lock: Mutex::new(()),
            next_id: AtomicU64::new(0),
        }
    }

    /// Return a usable cached stream. Expired and restored entries stay in the
    /// cache so `display` can report "re-resolve needed", but count as misses.
    pub fn get(&self, key: &ResolveKey) -> Option<ResolvedStreamInfo> {
        self.lookup(&key.storage(), (self.config.now)())
    }

    /// Display metadata for any stored entry, including expired/restored ones.
    pub fn display(&self, key: &ResolveKey) -> Option<DisplayInfo> {
        let state = lock(&self.state);
        state
            .entries
            .get(&key.storage())
            .map(|entry| entry.stream.display())
    }

    /// Store a freshly resolved stream with timestamps from the injected clock.
    pub fn put(&self, key: &ResolveKey, value: ResolvedStreamInfo) {
        let storage = key.storage();
        {
            let mut state = lock(&self.state);
            insert_entry(
                &mut state,
                &self.config,
                storage,
                timestamped(value, &self.config),
            );
        }
        self.save_if_enabled();
    }

    /// Cache-aside resolve. The closure runs at most once per key at a time;
    /// concurrent callers share its result or error. No process or network work
    /// happens here.
    pub fn get_or_resolve<F>(&self, key: &ResolveKey, resolve: F) -> ResolveResult
    where
        F: FnOnce() -> ResolveResult,
    {
        let storage = key.storage();
        if let Some(hit) = self.lookup(&storage, (self.config.now)()) {
            return Ok(hit);
        }

        let (flight, leader) = {
            let mut inflight = lock(&self.inflight);
            if let Some(existing) = inflight.get(&storage) {
                (Arc::clone(existing), false)
            } else {
                let flight = Arc::new(Flight::new(self.next_request_id()));
                inflight.insert(storage.clone(), Arc::clone(&flight));
                (flight, true)
            }
        };
        if !leader {
            return wait_for_flight(&flight);
        }

        // A panicking resolve must not leave followers blocked forever.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(resolve))
            .unwrap_or_else(|_| Err("resolve panicked".to_owned()));

        if !self.is_current(&storage, &flight) {
            return Err(SUPERSEDED.to_owned());
        }
        if let Ok(stream) = &result {
            let mut state = lock(&self.state);
            insert_entry(
                &mut state,
                &self.config,
                storage.clone(),
                timestamped(stream.clone(), &self.config),
            );
        }
        publish(&flight, result.clone());
        self.finish_flight(&storage, &flight);
        if result.is_ok() {
            self.save_if_enabled();
        }
        result
    }

    /// Register an explicit resolve attempt. A newer id supersedes any older
    /// in-flight resolve for the same key.
    pub fn begin_resolve(&self, key: &ResolveKey) -> RequestId {
        let id = self.next_request_id();
        let mut inflight = lock(&self.inflight);
        if let Some(old) = inflight.get(&key.storage()) {
            publish(old, Err(SUPERSEDED.to_owned()));
        }
        inflight.insert(key.storage(), Arc::new(Flight::new(id)));
        id
    }

    /// Publish a worker's successful resolve. Returns false for a stale,
    /// superseded or duplicate result; such results are never cached.
    pub fn resolve_succeeded(
        &self,
        key: &ResolveKey,
        id: RequestId,
        value: ResolvedStreamInfo,
    ) -> bool {
        let storage = key.storage();
        let flight = {
            let inflight = lock(&self.inflight);
            match inflight.get(&storage) {
                Some(flight) if flight.id == id => Arc::clone(flight),
                _ => return false,
            }
        };
        let stream = timestamped(value, &self.config);
        {
            let mut pending = lock(&flight.state);
            if pending.is_some() {
                return false;
            }
            *pending = Some(Ok(stream.clone()));
            flight.cv.notify_all();
        }
        {
            let mut state = lock(&self.state);
            insert_entry(&mut state, &self.config, storage.clone(), stream);
        }
        self.finish_flight(&storage, &flight);
        self.save_if_enabled();
        true
    }

    /// Publish a worker's failure. Returns false for a stale or duplicate id.
    pub fn resolve_failed(&self, key: &ResolveKey, id: RequestId, error: &str) -> bool {
        let storage = key.storage();
        let flight = {
            let inflight = lock(&self.inflight);
            match inflight.get(&storage) {
                Some(flight) if flight.id == id => Arc::clone(flight),
                _ => return false,
            }
        };
        let message = safe_error(error);
        {
            let mut pending = lock(&flight.state);
            if pending.is_some() {
                return false;
            }
            *pending = Some(Err(message));
            flight.cv.notify_all();
        }
        self.finish_flight(&storage, &flight);
        true
    }

    /// Drop every cached entry and abort in-flight resolves so a late result
    /// cannot repopulate the cleared cache. Returns the number removed.
    pub fn clear(&self) -> usize {
        {
            let inflight = lock(&self.inflight);
            for flight in inflight.values() {
                publish(flight, Err("cache cleared".to_owned()));
            }
        }
        let removed = {
            let mut state = lock(&self.state);
            let removed = state.entries.len();
            state.entries.clear();
            state.order.clear();
            state.bytes = 0;
            removed
        };
        self.save_if_enabled();
        removed
    }

    /// Remove expired and restored entries. Returns the number removed.
    pub fn prune(&self) -> usize {
        let now = (self.config.now)();
        let keys: Vec<String> = {
            let state = lock(&self.state);
            state
                .order
                .iter()
                .filter(|key| {
                    state
                        .entries
                        .get(*key)
                        .is_some_and(|entry| is_expired(&entry.stream, now, self.config.ttl))
                })
                .cloned()
                .collect()
        };
        let removed = {
            let mut state = lock(&self.state);
            keys.iter()
                .map(|key| {
                    state.expired += 1;
                    remove_entry(&mut state, key)
                })
                .sum()
        };
        self.save_if_enabled();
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
            entries: state.entries.len() as u64,
            bytes: state.bytes as u64,
        }
    }

    /// Write the current snapshot now. Mutations also save automatically.
    pub fn flush(&self) {
        self.save_if_enabled();
    }

    fn next_request_id(&self) -> RequestId {
        RequestId(self.next_id.fetch_add(1, AtomicOrdering::Relaxed) + 1)
    }

    fn is_current(&self, storage: &str, flight: &Arc<Flight>) -> bool {
        let inflight = lock(&self.inflight);
        inflight
            .get(storage)
            .is_some_and(|current| Arc::ptr_eq(current, flight))
    }

    fn finish_flight(&self, storage: &str, flight: &Arc<Flight>) {
        let mut inflight = lock(&self.inflight);
        if inflight
            .get(storage)
            .is_some_and(|current| Arc::ptr_eq(current, flight))
        {
            inflight.remove(storage);
        }
    }

    fn lookup(&self, storage: &str, now: SystemTime) -> Option<ResolvedStreamInfo> {
        let mut state = lock(&self.state);
        let entry = state.entries.get(storage);
        if entry.is_some_and(|entry| is_expired(&entry.stream, now, self.config.ttl)) {
            state.misses += 1;
            return None;
        }
        let found = entry.map(|entry| entry.stream.clone());
        if found.is_some() {
            touch(&mut state.order, storage);
            state.hits += 1;
        } else {
            state.misses += 1;
        }
        found
    }

    fn save_if_enabled(&self) {
        let Some(dir) = &self.config.dir else {
            return;
        };
        let _save_guard = lock(&self.save_lock);
        let snapshot: Vec<(String, ResolvedStreamInfo)> = {
            let state = lock(&self.state);
            state
                .order
                .iter()
                .filter_map(|key| {
                    state
                        .entries
                        .get(key)
                        .map(|entry| (key.clone(), entry.stream.clone()))
                })
                .collect()
        };
        let file = CacheFile {
            version: SCHEMA_VERSION,
            entries: snapshot
                .into_iter()
                .map(|(key, stream)| FileEntry {
                    key: safe_text(&key),
                    title: safe_text(&stream.title),
                    duration: stream.duration,
                    uploader: stream.uploader.as_deref().map(safe_text),
                    formats: stream.formats.iter().map(safe_format).collect(),
                    chosen: safe_format(&stream.chosen),
                    resolved_at_ms: to_millis(stream.resolved_at),
                    expires_at_ms: to_millis(stream.expires_at),
                    // No stream_url, headers or raw key: only safe display data.
                })
                .collect(),
        };
        let Ok(json) = serde_json::to_vec(&file) else {
            diag::warn("yt-dlp cache: could not serialize snapshot");
            return;
        };
        if json.len() as u64 > MAX_DISK_BYTES {
            diag::warn("yt-dlp cache: snapshot exceeded the disk size cap; not saving");
            return;
        }
        if let Err(error) = write_atomic(&dir.join(FILE_NAME), &json) {
            diag::warn(format_args!(
                "yt-dlp cache: could not save snapshot: {error}"
            ));
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn publish(flight: &Flight, result: ResolveResult) {
    let mut pending = lock(&flight.state);
    if pending.is_none() {
        *pending = Some(result);
        flight.cv.notify_all();
    }
}

fn wait_for_flight(flight: &Flight) -> ResolveResult {
    let mut pending = lock(&flight.state);
    while pending.is_none() {
        pending = flight.cv.wait(pending).unwrap_or_else(|e| e.into_inner());
    }
    match pending.as_ref() {
        Some(Ok(stream)) => Ok(stream.clone()),
        Some(Err(error)) => Err(error.clone()),
        None => Err("resolve did not produce a result".to_owned()),
    }
}

fn timestamped(mut stream: ResolvedStreamInfo, config: &CacheConfig) -> ResolvedStreamInfo {
    let now = (config.now)();
    stream.resolved_at = now;
    stream.expires_at = now.checked_add(config.ttl).unwrap_or(now);
    stream.needs_resolve = false;
    stream
}

fn is_expired(stream: &ResolvedStreamInfo, now: SystemTime, ttl: Duration) -> bool {
    stream.needs_resolve || ttl.is_zero() || now.duration_since(stream.expires_at).is_ok()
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

fn insert_entry(state: &mut State, config: &CacheConfig, key: String, stream: ResolvedStreamInfo) {
    let bytes = estimate_bytes(&key, &stream);
    if bytes > config.max_bytes {
        return;
    }
    remove_entry(state, &key);
    state.entries.insert(key.clone(), Entry { stream, bytes });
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

fn estimate_bytes(key: &str, stream: &ResolvedStreamInfo) -> usize {
    let mut bytes = size_of::<ResolvedStreamInfo>()
        + key.len()
        + stream.title.len()
        + stream.uploader.as_ref().map_or(0, String::len)
        + stream.stream_url.len()
        + stream.formats.len() * size_of::<FormatInfo>();
    for format in stream.formats.iter().chain(std::iter::once(&stream.chosen)) {
        bytes += format.codec.len();
    }
    bytes
}

fn safe_text(text: &str) -> String {
    ytdlp::redact_urls_in_text(text)
}

fn safe_format(format: &FormatInfo) -> FormatInfo {
    FormatInfo {
        height: format.height,
        codec: safe_text(&format.codec),
        fps: format.fps.filter(|fps| fps.is_finite()),
        size: format.size,
    }
}

fn safe_error(error: &str) -> String {
    let clean = safe_text(error);
    clean.chars().take(2048).collect()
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

#[derive(Serialize, Deserialize)]
struct CacheFile {
    version: u32,
    entries: Vec<FileEntry>,
}

#[derive(Serialize, Deserialize)]
struct FileEntry {
    key: String,
    title: String,
    duration: Option<f64>,
    uploader: Option<String>,
    formats: Vec<FormatInfo>,
    chosen: FormatInfo,
    resolved_at_ms: u64,
    expires_at_ms: u64,
}

/// Corrupt, stale-version, oversized and replay-unsafe snapshots are ignored.
/// Persisted entries are marked `needs_resolve`: their URL was never saved.
fn load_entries(config: &CacheConfig) -> Vec<(String, ResolvedStreamInfo)> {
    let Some(dir) = &config.dir else {
        return Vec::new();
    };
    let path = dir.join(FILE_NAME);
    let metadata = match fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_DISK_BYTES => metadata,
        Ok(_) => {
            diag::warn("yt-dlp cache: snapshot exceeds the disk size cap; ignoring");
            return Vec::new();
        }
        Err(_) => return Vec::new(),
    };
    let Ok(bytes) = fs::read(&path) else {
        return Vec::new();
    };
    let Ok(file) = serde_json::from_slice::<CacheFile>(&bytes) else {
        diag::warn(format_args!(
            "yt-dlp cache: ignoring corrupt snapshot ({} bytes)",
            metadata.len()
        ));
        return Vec::new();
    };
    if file.version != SCHEMA_VERSION || file.entries.len() > config.max_entries.saturating_mul(4) {
        diag::warn("yt-dlp cache: ignoring snapshot with an unsupported schema or entry count");
        return Vec::new();
    }
    file.entries
        .into_iter()
        .filter(|entry| {
            !entry.key.is_empty()
                && entry.key.len() <= MAX_KEY_LEN
                && entry.formats.len() <= MAX_FORMATS
                && entry.chosen.codec.len() <= MAX_CODEC_LEN
        })
        .map(|entry| {
            let stream = ResolvedStreamInfo {
                title: entry.title,
                duration: entry.duration.filter(|duration| duration.is_finite()),
                uploader: entry.uploader,
                formats: entry.formats,
                chosen: entry.chosen,
                stream_url: String::new(),
                resolved_at: from_millis(entry.resolved_at_ms),
                expires_at: from_millis(entry.expires_at_ms),
                needs_resolve: true,
            };
            (entry.key, stream)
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;
    use std::thread;

    const SECRET_URL: &str =
        "https://media.example.test/private/path.mp4?signature=SECRET-SIG&token=SECRET-TOKEN";

    fn base_time() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nova-ytdlp-cache-test-{}-{label}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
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
            now,
        }
    }

    fn format(height: Option<u32>, codec: &str) -> FormatInfo {
        FormatInfo {
            height,
            codec: codec.to_owned(),
            fps: Some(30.0),
            size: Some(4096),
        }
    }

    fn stream(title: &str, height: Option<u32>, codec: &str) -> ResolvedStreamInfo {
        ResolvedStreamInfo::new(
            title.to_owned(),
            Some(42.0),
            Some("uploader".to_owned()),
            vec![format(height, codec)],
            format(height, codec),
            SECRET_URL.to_owned(),
        )
    }

    fn key(height: Option<u32>, codec: &str) -> ResolveKey {
        ResolveKey::for_video("youtube", "video-1", height, codec)
    }

    #[test]
    fn hit_miss_and_height_codec_variants_are_separate_keys() {
        let (now, _) = clock();
        let cache = YtdlpCache::new(config(None, now));
        let p720 = key(Some(720), "h264+aac");
        let p1080 = key(Some(1080), "av01+opus");
        let alt_codec = key(Some(720), "vp9+opus");

        assert!(cache.get(&p720).is_none());
        assert!(cache.get(&p1080).is_none());
        cache.put(&p720, stream("720p h264", Some(720), "h264+aac"));
        cache.put(&p1080, stream("1080p av01", Some(1080), "av01+opus"));

        assert_eq!(cache.get(&p720).unwrap().title, "720p h264");
        assert_eq!(cache.get(&p1080).unwrap().title, "1080p av01");
        assert!(cache.get(&alt_codec).is_none(), "codec changes the key");
        assert_eq!(cache.stats().hits, 2);
        assert_eq!(cache.stats().misses, 3);
        assert_eq!(cache.stats().entries, 2);

        let url_key = ResolveKey::for_url(
            "https://example.test/watch?v=video-1",
            Some(720),
            "h264+aac",
        );
        assert!(cache.get(&url_key).is_none(), "url identity is separate");
        cache.put(&url_key, stream("url", Some(720), "h264+aac"));
        assert_eq!(cache.get(&url_key).unwrap().title, "url");
        assert!(!format!("{url_key:?}").contains("watch?v"));
    }

    #[test]
    fn ttl_expiry_keeps_display_metadata_until_pruned() {
        let (now, handle) = clock();
        let cache = YtdlpCache::new(config(None, now));
        let key = key(Some(720), "h264+aac");
        cache.put(&key, stream("expiring", Some(720), "h264+aac"));
        assert!(cache.get(&key).is_some());

        *lock(&handle) = base_time() + Duration::from_secs(61);
        assert!(cache.get(&key).is_none());
        let display = cache.display(&key).unwrap();
        assert_eq!(display.title, "expiring");
        assert_eq!(display.formats.len(), 1);
        assert!(!display.needs_resolve);
        assert_eq!(cache.prune(), 1);
        assert!(cache.display(&key).is_none());
        assert_eq!(cache.stats().expired, 1);
    }

    #[test]
    fn concurrent_callers_share_one_in_flight_resolve() {
        let (now, _) = clock();
        let cache = Arc::new(YtdlpCache::new(config(None, now)));
        let key = Arc::new(key(Some(720), "h264+aac"));
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let cache = Arc::clone(&cache);
                let key = Arc::clone(&key);
                let calls = Arc::clone(&calls);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    cache
                        .get_or_resolve(&key, || {
                            calls.fetch_add(1, Ordering::SeqCst);
                            thread::sleep(Duration::from_millis(40));
                            Ok(stream("shared", Some(720), "h264+aac"))
                        })
                        .expect("resolve succeeds")
                })
            })
            .collect();
        for thread in threads {
            assert_eq!(thread.join().unwrap().title, "shared");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(cache.stats().entries, 1);
        assert_eq!(cache.get(&key).unwrap().title, "shared");
    }

    #[test]
    fn stale_and_duplicate_results_are_rejected_by_request_id() {
        let (now, _) = clock();
        let cache = YtdlpCache::new(config(None, now));
        let key = key(Some(720), "h264+aac");
        let old = cache.begin_resolve(&key);
        let fresh = cache.begin_resolve(&key);
        assert_ne!(old, fresh);

        assert!(!cache.resolve_succeeded(&key, old, stream("old", Some(720), "h264+aac")));
        assert!(cache.get(&key).is_none(), "stale result is never cached");
        assert!(cache.resolve_succeeded(&key, fresh, stream("fresh", Some(720), "h264+aac")));
        assert_eq!(cache.get(&key).unwrap().title, "fresh");
        assert!(!cache.resolve_failed(&key, fresh, "duplicate failure"));

        let next = cache.begin_resolve(&key);
        assert!(!cache.resolve_succeeded(&key, fresh, stream("late", Some(720), "h264+aac")));
        assert!(cache.resolve_failed(&key, next, "https://x.test/?token=SECRET-TOKEN"));
        assert_eq!(
            cache.get(&key).unwrap().title,
            "fresh",
            "failure keeps prior value"
        );
    }

    #[test]
    fn lru_and_byte_bounds_evict_the_least_recently_used_entry() {
        let (now, _) = clock();
        let a = key(Some(240), "h264+aac");
        let b = key(Some(360), "h264+aac");
        let c = key(Some(480), "h264+aac");

        let mut policy = config(None, now.clone());
        policy.max_entries = 2;
        let cache = YtdlpCache::new(policy);
        cache.put(&a, stream("a", Some(240), "h264+aac"));
        cache.put(&b, stream("b", Some(360), "h264+aac"));
        assert!(cache.get(&a).is_some());
        cache.put(&c, stream("c", Some(480), "h264+aac"));
        assert!(cache.get(&b).is_none());
        assert!(cache.get(&a).is_some());
        assert!(cache.get(&c).is_some());
        assert_eq!(cache.stats().evictions, 1);

        let budget = estimate_bytes(&a.storage(), &stream("a", Some(240), "h264+aac"));
        let mut policy = config(None, now);
        policy.max_bytes = budget + 1;
        let cache = YtdlpCache::new(policy);
        cache.put(&a, stream("a", Some(240), "h264+aac"));
        cache.put(&b, stream("b", Some(360), "h264+aac"));
        assert!(cache.stats().bytes as usize <= budget + 1);
        assert!(cache.get(&a).is_none());
        assert!(cache.get(&b).is_some());
    }

    #[test]
    fn snapshot_redacts_secrets_and_marks_entries_needing_resolve() {
        let dir = temp_dir("persist");
        let (now, _) = clock();
        let cache = YtdlpCache::new(config(Some(dir.clone()), now.clone()));
        let key = ResolveKey::for_url(
            "https://example.test/watch?v=video-1&token=RAW-URL-TOKEN",
            Some(720),
            "h264+aac",
        );
        cache.put(&key, stream("Persisted", Some(720), "h264+aac"));
        cache.flush();

        let json = fs::read_to_string(dir.join(FILE_NAME)).unwrap();
        for needle in [
            "SECRET-SIG",
            "SECRET-TOKEN",
            "RAW-URL-TOKEN",
            "stream_url",
            "http_headers",
            "watch?v",
            "private/path",
        ] {
            assert!(!json.contains(needle), "snapshot leaked {needle}: {json}");
        }

        let restored = YtdlpCache::new(config(Some(dir.clone()), now));
        assert!(
            restored.get(&key).is_none(),
            "restored URL must be re-resolved"
        );
        let display = restored.display(&key).unwrap();
        assert!(display.needs_resolve);
        assert_eq!(display.title, "Persisted");
        assert_eq!(display.chosen.codec, "h264+aac");
        assert!(!format!("{display:?}").contains("SECRET"));
        restored.put(&key, stream("Fresh", Some(720), "h264+aac"));
        assert_eq!(restored.get(&key).unwrap().title, "Fresh");
        assert!(!restored.display(&key).unwrap().needs_resolve);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn corrupt_and_oversized_snapshots_are_ignored() {
        let dir = temp_dir("corrupt");
        let path = dir.join(FILE_NAME);
        let (now, _) = clock();
        fs::write(&path, b"not json").unwrap();
        assert_eq!(
            YtdlpCache::new(config(Some(dir.clone()), now.clone()))
                .stats()
                .entries,
            0
        );
        fs::write(&path, vec![b'x'; MAX_DISK_BYTES as usize + 1]).unwrap();
        assert_eq!(
            YtdlpCache::new(config(Some(dir.clone()), now.clone()))
                .stats()
                .entries,
            0
        );
        fs::write(&path, r#"{"version":99,"entries":[]}"#).unwrap();
        assert_eq!(
            YtdlpCache::new(config(Some(dir.clone()), now.clone()))
                .stats()
                .entries,
            0
        );
        fs::write(
            &path,
            r#"{"version":1,"entries":[{"key":"","title":"x","duration":null,"uploader":null,"formats":[],"chosen":{"height":null,"codec":"","fps":null,"size":null},"resolved_at_ms":0,"expires_at_ms":0}]}"#,
        )
        .unwrap();
        assert_eq!(YtdlpCache::new(config(Some(dir), now)).stats().entries, 0);
    }

    #[test]
    fn clear_drops_every_entry() {
        let (now, _) = clock();
        let cache = YtdlpCache::new(config(None, now));
        cache.put(
            &key(Some(240), "h264+aac"),
            stream("a", Some(240), "h264+aac"),
        );
        cache.put(
            &key(Some(480), "h264+aac"),
            stream("b", Some(480), "h264+aac"),
        );
        assert_eq!(cache.clear(), 2);
        assert_eq!(cache.stats().entries, 0);
        assert!(cache.get(&key(Some(240), "h264+aac")).is_none());
    }
}

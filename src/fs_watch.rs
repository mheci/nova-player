//! UI-free, polling filesystem watcher for library folders.
//!
//! Each `poll` walks the roots inside depth/entry bounds and diffs the result
//! against the last observed snapshot. No OS watch API, thread or clock is used:
//! the host supplies `Instant`, so debounce deadlines are driven by virtual time
//! in tests. Changes are coalesced per path until the debounce deadline, then
//! delivered as added/removed/changed events; a directory that moved without a
//! tracked-file delta yields `RescanNeeded` so the host can do a full scan.
//! Temp/partial, hidden/system files and links are skipped, and cycles are
//! bounded by canonical-path dedup plus a depth cap.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::library_scan::{is_hidden_or_system, is_link};
use crate::player::{is_media, is_playlist, path_key};
use crate::subs::is_subtitle;

/// Default maximum descent below a root.
pub const DEFAULT_MAX_DEPTH: usize = 32;
/// Default maximum number of tracked files in one walk.
pub const DEFAULT_MAX_ENTRIES: usize = 100_000;
/// Default maximum number of change events emitted in one poll.
pub const DEFAULT_MAX_CHANGES: usize = 1_000;
/// Default quiet period before a change is reported.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(250);

const PERSIST_VERSION: u8 = 1;

/// Bounds for one walk and one event flush. Exceeding depth or entries fails the
/// root; exceeding changes reports an error and drops the excess events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchLimits {
    pub max_depth: usize,
    pub max_entries: usize,
    pub max_changes: usize,
}

impl Default for WatchLimits {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_MAX_DEPTH,
            max_entries: DEFAULT_MAX_ENTRIES,
            max_changes: DEFAULT_MAX_CHANGES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchConfig {
    pub debounce: Duration,
    pub limits: WatchLimits,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            debounce: DEFAULT_DEBOUNCE,
            limits: WatchLimits::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStamp {
    pub modified: SystemTime,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirStamp {
    pub modified: SystemTime,
}

/// Everything the watcher observes under one root, keyed by normalized path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    files: BTreeMap<String, FileEntry>,
    dirs: BTreeMap<String, DirEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FileEntry {
    path: PathBuf,
    stamp: FileStamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DirEntry {
    path: PathBuf,
    stamp: DirStamp,
}

/// A debounced, coalesced change ready for the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Added {
        root: PathBuf,
        path: PathBuf,
        stamp: FileStamp,
    },
    Removed {
        root: PathBuf,
        path: PathBuf,
        stamp: FileStamp,
    },
    Changed {
        root: PathBuf,
        path: PathBuf,
        before: FileStamp,
        after: FileStamp,
    },
    /// A directory changed without a tracked-file delta; the host may rescan it.
    RescanNeeded { root: PathBuf, path: PathBuf },
    /// A root could not be walked, or its events were capped this pass.
    Error { root: PathBuf, message: String },
}

#[derive(Debug)]
pub enum WatchError {
    Io { path: PathBuf, source: io::Error },
    Depth { path: PathBuf, max_depth: usize },
    Entries { max_entries: usize },
}

impl fmt::Display for WatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Depth { path, max_depth } => {
                write!(
                    f,
                    "maximum watch depth {max_depth} exceeded at {}",
                    path.display()
                )
            }
            Self::Entries { max_entries } => {
                write!(f, "watch entry limit {max_entries} exceeded")
            }
        }
    }
}

impl std::error::Error for WatchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Serializable baselines for the host to store between sessions. Pending
/// debounce state is intentionally not persisted: a restart rebaselines.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedState {
    #[serde(default = "default_version")]
    pub version: u8,
    #[serde(default)]
    pub roots: Vec<PersistedRoot>,
}

fn default_version() -> u8 {
    PERSIST_VERSION
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedRoot {
    pub path: PathBuf,
    pub snapshot: Snapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ChangeKind {
    File,
    Dir,
}

#[derive(Debug, Clone)]
struct PendingChange {
    path: PathBuf,
    before: Option<FileStamp>,
    after: Option<FileStamp>,
    ready_at: Instant,
}

#[derive(Debug, Clone)]
struct RootState {
    path: PathBuf,
    baseline: Snapshot,
    /// Last reported walk failure, so it is emitted only on transition.
    error: Option<String>,
    /// A newly added root is baselined silently on its first successful poll.
    fresh: bool,
}

/// Pure filesystem watcher. The host owns time and calls `poll`; nothing here
/// touches SQLite, the UI or the network.
#[derive(Debug)]
pub struct FsWatcher {
    config: WatchConfig,
    roots: BTreeMap<String, RootState>,
    pending: BTreeMap<(String, ChangeKind, String), PendingChange>,
    suspended: bool,
    rebaseline: bool,
}

impl FsWatcher {
    pub fn new(config: WatchConfig) -> Self {
        Self {
            config,
            roots: BTreeMap::new(),
            pending: BTreeMap::new(),
            suspended: false,
            rebaseline: false,
        }
    }

    /// Add one root. Duplicates by normalized path are ignored.
    pub fn add_root(&mut self, path: PathBuf) -> bool {
        let key = path_key(&path);
        if self.roots.contains_key(&key) {
            return false;
        }
        self.roots.insert(
            key,
            RootState {
                path,
                baseline: Snapshot::default(),
                error: None,
                fresh: true,
            },
        );
        true
    }

    /// Stop watching a root and drop anything pending for it.
    pub fn remove_root(&mut self, path: &Path) -> bool {
        let key = path_key(path);
        if self.roots.remove(&key).is_none() {
            return false;
        }
        self.pending.retain(|(root, _, _), _| root != &key);
        true
    }

    /// Replace the watched set, for example from enabled library sources.
    /// Preexisting roots keep their baselines; new roots are baselined silently.
    pub fn set_roots(&mut self, paths: &[PathBuf]) {
        let desired: BTreeMap<String, PathBuf> = paths
            .iter()
            .map(|path| (path_key(path), path.clone()))
            .collect();
        self.roots.retain(|key, _| desired.contains_key(key));
        let mut moved = Vec::new();
        for (key, path) in desired {
            match self.roots.get_mut(&key) {
                Some(state) if state.path != path => {
                    state.path = path;
                    moved.push(key);
                }
                Some(_) => {}
                None => {
                    self.roots.insert(
                        key,
                        RootState {
                            path,
                            baseline: Snapshot::default(),
                            error: None,
                            fresh: true,
                        },
                    );
                }
            }
        }
        for key in moved {
            self.pending.retain(|(root, _, _), _| root != &key);
        }
        self.pending
            .retain(|(root, _, _), _| self.roots.contains_key(root));
    }

    pub fn roots(&self) -> Vec<&Path> {
        self.roots
            .values()
            .map(|state| state.path.as_path())
            .collect()
    }

    /// Stop walking and delivering events. Pending changes are discarded.
    pub fn suspend(&mut self) {
        self.suspended = true;
        self.pending.clear();
    }

    /// Resume watching. The next poll rebaselines silently, so changes made
    /// while suspended are not replayed as fresh events.
    pub fn resume(&mut self) {
        if self.suspended {
            self.suspended = false;
            self.rebaseline = true;
        }
    }

    pub fn is_suspended(&self) -> bool {
        self.suspended
    }

    pub fn error(&self, root: &Path) -> Option<&str> {
        self.roots
            .get(&path_key(root))
            .and_then(|state| state.error.as_deref())
    }

    /// Take a snapshot of every root, queue diffs and flush anything whose
    /// debounce deadline has passed. Errors are reported per root and do not
    /// disturb that root's last good baseline.
    pub fn poll(&mut self, now: Instant) -> Vec<Event> {
        if self.suspended {
            return Vec::new();
        }
        let rebaseline = std::mem::take(&mut self.rebaseline);
        let mut events = Vec::new();
        let roots = std::mem::take(&mut self.roots);
        for (key, mut state) in roots {
            match capture(&state.path, self.config.limits) {
                Ok(observed) => {
                    state.error = None;
                    if !rebaseline && !state.fresh {
                        diff(self, &key, &state.baseline, &observed, now);
                    }
                    state.baseline = observed;
                    state.fresh = false;
                }
                Err(error) => {
                    let message = error.to_string();
                    if state.error.as_deref() != Some(message.as_str()) {
                        state.error = Some(message.clone());
                        events.push(Event::Error {
                            root: state.path.clone(),
                            message,
                        });
                    }
                }
            }
            self.roots.insert(key, state);
        }
        events.extend(self.flush(now));
        events
    }

    /// Export current baselines; the host can serialize this however it likes.
    pub fn export_state(&self) -> PersistedState {
        PersistedState {
            version: PERSIST_VERSION,
            roots: self
                .roots
                .values()
                .map(|state| PersistedRoot {
                    path: state.path.clone(),
                    snapshot: state.baseline.clone(),
                })
                .collect(),
        }
    }

    /// Restore baselines for roots that are still watched. Rejected states and
    /// unknown roots leave the watcher untouched.
    pub fn import_state(&mut self, state: PersistedState) -> bool {
        if state.version != PERSIST_VERSION {
            return false;
        }
        for root in state.roots {
            let key = path_key(&root.path);
            if let Some(current) = self.roots.get_mut(&key) {
                current.baseline = root.snapshot;
                current.fresh = false;
                self.pending
                    .retain(|(pending_root, _, _), _| pending_root != &key);
            }
        }
        true
    }

    fn record(
        &mut self,
        root_key: &str,
        kind: ChangeKind,
        path: PathBuf,
        before: Option<FileStamp>,
        after: Option<FileStamp>,
        now: Instant,
    ) {
        let ready_at = now.checked_add(self.config.debounce).unwrap_or(now);
        let key = (root_key.to_owned(), kind, path_key(&path));
        match self.pending.get_mut(&key) {
            Some(pending) => {
                pending.after = after;
                if pending.ready_at < ready_at {
                    pending.ready_at = ready_at;
                }
            }
            None => {
                self.pending.insert(
                    key,
                    PendingChange {
                        path,
                        before,
                        after,
                        ready_at,
                    },
                );
            }
        }
    }

    fn flush(&mut self, now: Instant) -> Vec<Event> {
        let ready: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.ready_at <= now)
            .map(|(key, pending)| (key.clone(), pending.clone()))
            .collect();
        if ready.is_empty() {
            return Vec::new();
        }
        let mut events = Vec::new();
        let mut capped_roots = BTreeSet::new();
        for (index, (key, pending)) in ready.into_iter().enumerate() {
            self.pending.remove(&key);
            let Some(root) = self.roots.get(&key.0).map(|state| state.path.clone()) else {
                continue;
            };
            if index >= self.config.limits.max_changes {
                capped_roots.insert(key.0);
                continue;
            }
            let event = match key.1 {
                ChangeKind::Dir => Event::RescanNeeded {
                    root,
                    path: pending.path,
                },
                ChangeKind::File => match (pending.before, pending.after) {
                    (None, Some(stamp)) => Event::Added {
                        root,
                        path: pending.path,
                        stamp,
                    },
                    (Some(stamp), None) => Event::Removed {
                        root,
                        path: pending.path,
                        stamp,
                    },
                    (Some(before), Some(after)) if before != after => Event::Changed {
                        root,
                        path: pending.path,
                        before,
                        after,
                    },
                    // Added then removed (or reverted) within the window.
                    _ => continue,
                },
            };
            events.push(event);
        }
        for root_key in capped_roots {
            if let Some(state) = self.roots.get(&root_key) {
                events.push(Event::Error {
                    root: state.path.clone(),
                    message: format!(
                        "change limit {} exceeded; rescan needed",
                        self.config.limits.max_changes
                    ),
                });
            }
        }
        events
    }
}

fn diff(
    watcher: &mut FsWatcher,
    root_key: &str,
    before: &Snapshot,
    after: &Snapshot,
    now: Instant,
) {
    for (key, entry) in &after.files {
        match before.files.get(key) {
            None => watcher.record(
                root_key,
                ChangeKind::File,
                entry.path.clone(),
                None,
                Some(entry.stamp),
                now,
            ),
            Some(old) if old.stamp != entry.stamp => watcher.record(
                root_key,
                ChangeKind::File,
                entry.path.clone(),
                Some(old.stamp),
                Some(entry.stamp),
                now,
            ),
            _ => {}
        }
    }
    for (key, entry) in &before.files {
        if !after.files.contains_key(key) {
            watcher.record(
                root_key,
                ChangeKind::File,
                entry.path.clone(),
                Some(entry.stamp),
                None,
                now,
            );
        }
    }
    for (key, entry) in &after.dirs {
        match before.dirs.get(key) {
            None => watcher.record(
                root_key,
                ChangeKind::Dir,
                entry.path.clone(),
                None,
                None,
                now,
            ),
            Some(old)
                if old.stamp != entry.stamp && !has_file_delta(root_key, key, &watcher.pending) =>
            {
                watcher.record(
                    root_key,
                    ChangeKind::Dir,
                    entry.path.clone(),
                    None,
                    None,
                    now,
                );
            }
            _ => {}
        }
    }
    for (key, entry) in &before.dirs {
        if !after.dirs.contains_key(key) && !has_file_delta(root_key, key, &watcher.pending) {
            watcher.record(
                root_key,
                ChangeKind::Dir,
                entry.path.clone(),
                None,
                None,
                now,
            );
        }
    }
}

fn has_file_delta(
    root_key: &str,
    dir_key: &str,
    pending: &BTreeMap<(String, ChangeKind, String), PendingChange>,
) -> bool {
    pending.keys().any(|(root, kind, key)| {
        root == root_key
            && *kind == ChangeKind::File
            && (key == dir_key
                || key
                    .strip_prefix(dir_key)
                    .is_some_and(|rest| rest.starts_with('\0')))
    })
}

fn capture(root: &Path, limits: WatchLimits) -> Result<Snapshot, WatchError> {
    let metadata = fs::symlink_metadata(root).map_err(|source| WatchError::Io {
        path: root.to_path_buf(),
        source,
    })?;
    // An explicitly watched link is not a source in its own right.
    if is_link(&metadata) {
        return Ok(Snapshot::default());
    }
    let mut walk = WalkState {
        limits,
        visited: BTreeSet::new(),
        snapshot: Snapshot::default(),
    };
    walk.dir(root, 0)?;
    Ok(walk.snapshot)
}

struct WalkState {
    limits: WatchLimits,
    visited: BTreeSet<String>,
    snapshot: Snapshot,
}

impl WalkState {
    fn dir(&mut self, dir: &Path, depth: usize) -> Result<(), WatchError> {
        // Canonical identity prevents overlapping roots and cycles from being
        // walked twice; the depth cap bounds a cycle that cannot be resolved.
        let identity = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if !self.visited.insert(path_key(&identity)) {
            return Ok(());
        }
        let metadata = fs::symlink_metadata(dir).map_err(|source| WatchError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        self.snapshot.dirs.insert(
            path_key(dir),
            DirEntry {
                path: dir.to_path_buf(),
                stamp: DirStamp {
                    modified: metadata.modified().unwrap_or(UNIX_EPOCH),
                },
            },
        );

        let mut entries = Vec::new();
        for entry in fs::read_dir(dir).map_err(|source| WatchError::Io {
            path: dir.to_path_buf(),
            source,
        })? {
            entries.push(entry.map_err(|source| WatchError::Io {
                path: dir.to_path_buf(),
                source,
            })?);
        }
        entries.sort_by_key(|entry| entry.file_name());

        for entry in entries {
            let path = entry.path();
            // DirEntry::metadata does not follow links, so this also catches
            // junctions and other reparse points on Windows.
            let metadata = entry.metadata().map_err(|source| WatchError::Io {
                path: path.clone(),
                source,
            })?;
            if is_hidden_or_system(&path, &metadata)
                || is_link(&metadata)
                || path.file_name().is_some_and(is_ignored_name)
            {
                continue;
            }
            if metadata.is_dir() {
                let child_depth = depth + 1;
                if child_depth > self.limits.max_depth {
                    return Err(WatchError::Depth {
                        path,
                        max_depth: self.limits.max_depth,
                    });
                }
                self.dir(&path, child_depth)?;
            } else if metadata.is_file() && is_watched_file(&path) {
                if self.snapshot.files.len() >= self.limits.max_entries {
                    return Err(WatchError::Entries {
                        max_entries: self.limits.max_entries,
                    });
                }
                self.snapshot
                    .files
                    .entry(path_key(&path))
                    .or_insert(FileEntry {
                        path,
                        stamp: FileStamp {
                            modified: metadata.modified().unwrap_or(UNIX_EPOCH),
                            size: metadata.len(),
                        },
                    });
            }
        }
        Ok(())
    }
}

/// Media plus the sidecars a library may index; playlists are handled by
/// `library_scan` and are deliberately not library entries.
fn is_watched_file(path: &Path) -> bool {
    if is_playlist(path) {
        return false;
    }
    is_media(path)
        || is_subtitle(path)
        || matches!(
            path.extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ext.to_ascii_lowercase())
                .as_deref(),
            Some("nfo" | "cue")
        )
}

/// Files being downloaded or copied are not library entries yet.
fn is_ignored_name(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.starts_with('~')
        || lower.starts_with(".~")
        || lower.starts_with("._")
        || lower.ends_with('~')
        || [".tmp", ".part", ".partial", ".crdownload", ".download"]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            loop {
                let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("nova-fs-watch-{label}-{}-{id}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("create temp directory: {error}"),
                }
            }
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn dir(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(&path).unwrap();
            path
        }

        fn file(&self, name: &str, size: usize, second: u64) -> PathBuf {
            let path = self.0.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, vec![b'x'; size]).unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(second))
                .unwrap();
            path
        }

        fn remove(&self, name: &str) {
            fs::remove_file(self.0.join(name)).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Debug, Clone, Copy)]
    struct VirtualClock {
        now: Instant,
    }

    impl VirtualClock {
        fn new() -> Self {
            Self {
                now: Instant::now(),
            }
        }

        fn now(&self) -> Instant {
            self.now
        }

        fn advance(&mut self, duration: Duration) {
            self.now += duration;
        }
    }

    fn immediate() -> WatchConfig {
        WatchConfig {
            debounce: Duration::ZERO,
            ..WatchConfig::default()
        }
    }

    fn describe(event: &Event) -> String {
        match event {
            Event::Added { path, .. } => format!("added {}", path.display()),
            Event::Removed { path, .. } => format!("removed {}", path.display()),
            Event::Changed { path, .. } => format!("changed {}", path.display()),
            Event::RescanNeeded { path, .. } => format!("rescan {}", path.display()),
            Event::Error { root, message } => format!("error {} ({message})", root.display()),
        }
    }

    fn watched(watcher: &mut FsWatcher, clock: &VirtualClock, root: &Path) {
        assert!(watcher.add_root(root.to_path_buf()));
        assert!(
            watcher.poll(clock.now()).is_empty(),
            "new roots baseline silently"
        );
    }

    #[test]
    fn add_change_and_remove_files() {
        let clock = VirtualClock::new();
        let temp = TempDir::new("deltas");
        let mut watcher = FsWatcher::new(immediate());
        watched(&mut watcher, &clock, temp.path());

        let movie = temp.file("movie.mp4", 4, 10);
        let added = watcher.poll(clock.now());
        assert_eq!(added.len(), 1);
        assert!(matches!(
            &added[0],
            Event::Added { path, stamp, .. } if path == &movie && stamp.size == 4
        ));

        let changed = temp.file("movie.mp4", 8, 11);
        let events = watcher.poll(clock.now());
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            Event::Changed { path, before, after, .. }
                if path == &changed && before.size == 4 && after.size == 8
        ));

        temp.remove("movie.mp4");
        let events = watcher.poll(clock.now());
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], Event::Removed { path, .. } if path == &changed));
        assert!(watcher.poll(clock.now()).is_empty(), "no duplicate events");
    }

    #[test]
    fn debounces_and_coalesces_bursts() {
        let mut clock = VirtualClock::new();
        let temp = TempDir::new("debounce");
        let mut watcher = FsWatcher::new(WatchConfig {
            debounce: Duration::from_secs(1),
            ..WatchConfig::default()
        });
        watched(&mut watcher, &clock, temp.path());

        temp.file("clip.mkv", 4, 10);
        assert!(watcher.poll(clock.now()).is_empty());
        clock.advance(Duration::from_millis(100));
        let final_path = temp.file("clip.mkv", 8, 11);
        assert!(
            watcher.poll(clock.now()).is_empty(),
            "deadline was extended"
        );
        clock.advance(Duration::from_millis(800));
        assert!(
            watcher.poll(clock.now()).is_empty(),
            "still inside the window"
        );
        clock.advance(Duration::from_millis(200));
        let events = watcher.poll(clock.now());
        assert_eq!(
            events.iter().map(describe).collect::<Vec<_>>(),
            vec![format!("added {}", final_path.display())]
        );
        assert!(matches!(&events[0], Event::Added { stamp, .. } if stamp.size == 8));

        // An add followed by a remove inside the window cancels out.
        temp.file("temp.flac", 4, 12);
        watcher.poll(clock.now());
        clock.advance(Duration::from_millis(500));
        temp.remove("temp.flac");
        watcher.poll(clock.now());
        clock.advance(Duration::from_secs(1));
        assert!(watcher.poll(clock.now()).is_empty());
    }

    #[test]
    fn directory_changes_without_file_deltas_request_a_rescan() {
        let clock = VirtualClock::new();
        let temp = TempDir::new("rescan");
        let mut watcher = FsWatcher::new(immediate());
        watched(&mut watcher, &clock, temp.path());
        let nested = temp.dir("nested");

        let events = watcher.poll(clock.now());
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::RescanNeeded { path, .. } if path == &nested)),
            "{events:?}"
        );

        // A tracked file in that directory suppresses the redundant rescan.
        temp.file("nested/song.mp3", 4, 10);
        let events = watcher.poll(clock.now());
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], Event::Added { path, .. } if *path == temp.path().join("nested/song.mp3"))
        );
    }

    #[test]
    fn ignores_temp_partial_hidden_files_and_links() {
        let clock = VirtualClock::new();
        let temp = TempDir::new("ignored");
        let mut watcher = FsWatcher::new(immediate());
        let keep = temp.file("keep.mp4", 4, 10);
        watched(&mut watcher, &clock, temp.path());

        temp.file("~draft.mp4", 4, 10);
        temp.file("movie.mp4.part", 4, 10);
        temp.file("movie.mp4.crdownload", 4, 10);
        temp.file("._movie.mp4", 4, 10);
        temp.file(".hidden/secret.mp4", 4, 10);
        temp.file("list.m3u", 4, 10);
        temp.file("notes.txt", 4, 10);
        let events = watcher.poll(clock.now());
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(
            matches!(&events[0], Event::RescanNeeded { .. }),
            "{events:?}"
        );

        // A link to a tracked file is ignored too; skip if links are not allowed.
        let link = temp.path().join("link.mp4");
        let made = {
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_file(&keep, &link)
            }
            #[cfg(not(windows))]
            {
                std::os::unix::fs::symlink(&keep, &link)
            }
        };
        if made.is_err() {
            eprintln!("skipping link assertions: creating a link is not permitted here");
            return;
        }
        let events = watcher.poll(clock.now());
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, Event::Added { .. })),
            "{events:?}"
        );
        assert!(watcher.poll(clock.now()).is_empty());
        let _ = keep;
    }

    #[cfg(windows)]
    #[test]
    fn ignores_hidden_and_system_directories() {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::fs::MetadataExt;

        use crate::library_scan::is_hidden_attrs;

        unsafe extern "system" {
            fn SetFileAttributesW(file_name: *const u16, attributes: u32) -> i32;
        }

        let clock = VirtualClock::new();
        let temp = TempDir::new("hidden");
        let mut watcher = FsWatcher::new(immediate());
        watched(&mut watcher, &clock, temp.path());
        let hidden = temp.dir("vault");
        let wide: Vec<u16> = hidden.as_os_str().encode_wide().chain(Some(0)).collect();
        assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), 0x2 | 0x4) }, 0);
        let attrs = fs::metadata(&hidden)
            .expect("stat hidden dir")
            .file_attributes();
        if !is_hidden_attrs(attrs) {
            eprintln!(
                "skipping hidden-directory assertions: SetFileAttributesW did not stick \
                 (attributes {attrs:#x}); the OS/indexer may have reverted them"
            );
            return;
        }
        temp.file("vault/secret.mp4", 4, 10);

        let events = watcher.poll(clock.now());
        assert!(
            events.iter().all(|event| !matches!(
                event,
                Event::Added { path, .. } | Event::Changed { path, .. }
                    if path.starts_with(&hidden)
            )),
            "hidden directory leaked events: {events:?}"
        );
        assert!(
            events
                .iter()
                .all(|event| matches!(event, Event::RescanNeeded { .. } | Event::Error { .. })),
            "unexpected events for hidden directory: {events:?}"
        );
    }

    #[test]
    fn depth_and_entry_caps_fail_per_root() {
        let clock = VirtualClock::new();
        let temp = TempDir::new("caps");
        temp.file("a.mp4", 4, 10);
        temp.file("b.mp4", 4, 10);
        let mut watcher = FsWatcher::new(WatchConfig {
            limits: WatchLimits {
                max_entries: 1,
                ..WatchLimits::default()
            },
            ..WatchConfig::default()
        });
        assert!(watcher.add_root(temp.path().to_path_buf()));
        let events = watcher.poll(clock.now());
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Error { message, .. } if message.contains("watch entry limit 1 exceeded")
        )));
        assert!(watcher.error(temp.path()).is_some());
        assert!(
            watcher.poll(clock.now()).is_empty(),
            "errors are not repeated"
        );

        let deep = TempDir::new("deep");
        deep.file("one/two/song.mp3", 4, 10);
        let mut watcher = FsWatcher::new(WatchConfig {
            limits: WatchLimits {
                max_depth: 1,
                ..WatchLimits::default()
            },
            ..WatchConfig::default()
        });
        assert!(watcher.add_root(deep.path().to_path_buf()));
        assert!(watcher.poll(clock.now()).iter().any(|event| matches!(
            event,
            Event::Error { message, .. } if message.contains("maximum watch depth 1 exceeded")
        )));
    }

    #[test]
    fn change_cap_drops_excess_events() {
        let clock = VirtualClock::new();
        let temp = TempDir::new("change-cap");
        let mut watcher = FsWatcher::new(WatchConfig {
            debounce: Duration::ZERO,
            limits: WatchLimits {
                max_changes: 1,
                ..WatchLimits::default()
            },
        });
        watched(&mut watcher, &clock, temp.path());
        temp.file("a.mp4", 4, 10);
        temp.file("b.mp4", 4, 10);
        let events = watcher.poll(clock.now());
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::Added { .. }))
                .count(),
            1
        );
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Error { message, .. } if message.contains("change limit 1 exceeded")
        )));
        // Dropped changes are not replayed on the next pass.
        assert!(watcher.poll(clock.now()).is_empty());
    }

    #[test]
    fn missing_root_errors_without_affecting_other_roots() {
        let clock = VirtualClock::new();
        let a = TempDir::new("missing-a");
        let b = TempDir::new("missing-b");
        let mut watcher = FsWatcher::new(immediate());
        watched(&mut watcher, &clock, a.path());
        watched(&mut watcher, &clock, b.path());

        let gone = a.path().to_path_buf();
        fs::remove_dir_all(&gone).unwrap();
        let added = b.file("keep.mkv", 4, 10);
        let events = watcher.poll(clock.now());
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(events
            .iter()
            .any(|event| matches!(event, Event::Error { root, .. } if root == &gone)));
        assert!(events
            .iter()
            .any(|event| matches!(event, Event::Added { path, .. } if path == &added)));

        fs::create_dir(&gone).unwrap();
        let added = b.file("later.mkv", 8, 11);
        let events = watcher.poll(clock.now());
        assert!(watcher.error(&gone).is_none());
        assert!(events
            .iter()
            .any(|event| matches!(event, Event::Added { path, .. } if path == &added)));
    }

    #[test]
    fn suspend_and_resume_rebaseline_silently() {
        let mut clock = VirtualClock::new();
        let temp = TempDir::new("suspend");
        let mut watcher = FsWatcher::new(WatchConfig {
            debounce: Duration::from_secs(1),
            ..WatchConfig::default()
        });
        watched(&mut watcher, &clock, temp.path());

        let hidden_change = temp.file("during.mp4", 4, 10);
        watcher.suspend();
        assert!(watcher.is_suspended());
        assert!(watcher.poll(clock.now()).is_empty());
        clock.advance(Duration::from_secs(2));
        assert!(
            watcher.poll(clock.now()).is_empty(),
            "no events while suspended"
        );

        watcher.resume();
        assert!(watcher.poll(clock.now()).is_empty(), "resume rebaselines");
        let new_change = temp.file("after.mp4", 8, 11);
        watcher.poll(clock.now());
        clock.advance(Duration::from_secs(1));
        let events = watcher.poll(clock.now());
        assert_eq!(
            events.iter().map(describe).collect::<Vec<_>>(),
            vec![format!("added {}", new_change.display())]
        );
        assert!(matches!(&events[0], Event::Added { stamp, .. } if stamp.size == 8));
        let _ = hidden_change;
    }

    #[test]
    fn set_roots_baselines_new_roots_and_drops_removed_roots() {
        let clock = VirtualClock::new();
        let a = TempDir::new("membership-a");
        let b = TempDir::new("membership-b");
        let mut watcher = FsWatcher::new(immediate());
        watched(&mut watcher, &clock, a.path());
        a.file("queued.mp4", 4, 10);
        watcher.poll(clock.now()); // one pending Add for a
        b.file("existing.mp4", 4, 10);

        watcher.set_roots(&[b.path().to_path_buf()]);
        assert_eq!(watcher.roots(), vec![b.path()]);
        assert!(
            watcher.poll(clock.now()).is_empty(),
            "new root baselines silently"
        );

        let added = b.file("fresh.mp4", 8, 11);
        let events = watcher.poll(clock.now());
        assert_eq!(
            events.iter().map(describe).collect::<Vec<_>>(),
            vec![format!("added {}", added.display())]
        );
        assert!(!watcher.remove_root(a.path()), "already removed");
    }

    #[test]
    fn events_are_stable_across_roots_and_passes() {
        let clock = VirtualClock::new();
        let a = TempDir::new("order-a");
        let b = TempDir::new("order-b");
        let mut watcher = FsWatcher::new(immediate());
        watched(&mut watcher, &clock, b.path());
        watched(&mut watcher, &clock, a.path());

        let b_file = b.file("z.mp4", 4, 10);
        let a_file = a.file("a.mp4", 4, 10);
        let first = watcher.poll(clock.now());
        let expected = vec![
            format!("added {}", a_file.display()),
            format!("added {}", b_file.display()),
        ];
        assert_eq!(first.iter().map(describe).collect::<Vec<_>>(), expected);
        assert!(watcher.poll(clock.now()).is_empty());
    }

    #[test]
    fn persisted_state_restores_baselines() {
        let clock = VirtualClock::new();
        let temp = TempDir::new("persist");
        temp.file("existing.mp4", 4, 10);
        let mut first = FsWatcher::new(immediate());
        assert!(first.add_root(temp.path().to_path_buf()));
        assert!(first.poll(clock.now()).is_empty());
        let state = first.export_state();

        let mut restored = FsWatcher::new(immediate());
        assert!(!restored.import_state(PersistedState {
            version: 9,
            ..state.clone()
        }));
        assert!(restored.add_root(temp.path().to_path_buf()));
        assert!(restored.import_state(state));
        assert!(restored.poll(clock.now()).is_empty());

        let added = temp.file("new.mp4", 8, 11);
        let events = restored.poll(clock.now());
        assert_eq!(
            events.iter().map(describe).collect::<Vec<_>>(),
            vec![format!("added {}", added.display())]
        );
    }
}

//! File-backed production [`RecoveryStore`].
//!
//! Persists the recovery state from [`crate::crash_recovery`] as
//! `%APPDATA%\nova-player\recovery.json`. The file is a versioned envelope
//! around the state JSON, written through a temp file + rename so a crash can
//! never leave a half-written state behind. All operations are in-process
//! serialized (a single app instance is assumed) and fail open: an unreadable,
//! oversized, corrupt or unknown-version file is treated as no state.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::crash_recovery::{RecoveryStore, SNAPSHOT_MAX_AGE_SECS};

/// On-disk envelope version. Bump when the file layout changes.
pub const FILE_VERSION: u32 = 1;
/// Hard cap on the recovery file, mirroring `playlist_io`'s file limit.
pub const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Orphaned temp files older than this are removed by [`FileRecoveryStore::cleanup_stale`].
pub const STALE_TEMP_AGE_SECS: i64 = 24 * 60 * 60;

const FILE_NAME: &str = "recovery.json";

static FILE_LOCK: Mutex<()> = Mutex::new(());
static SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Serialize, Deserialize)]
struct Envelope {
    version: u32,
    state: String,
}

fn lock() -> MutexGuard<'static, ()> {
    FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Production recovery store rooted at a caller-supplied directory.
#[derive(Debug, Clone)]
pub struct FileRecoveryStore {
    root: PathBuf,
}

impl Default for FileRecoveryStore {
    fn default() -> Self {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        Self::new(base.join("nova-player"))
    }
}

impl FileRecoveryStore {
    /// Use `root` as the parent directory of `recovery.json` (tests pass a temp dir).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn path(&self) -> PathBuf {
        self.root.join(FILE_NAME)
    }

    pub fn exists(&self) -> bool {
        self.path().is_file()
    }

    /// True when the persisted state still carries an active-run marker
    /// (`running: true`) from a prior session. Fail open: missing, unreadable,
    /// corrupt or unknown-version state is treated as a clean shutdown.
    pub fn was_unclean(&self) -> bool {
        let _guard = lock();
        let Some(envelope) = Self::read_state(&self.path()) else {
            return false;
        };
        serde_json::from_str::<Value>(&envelope.state)
            .ok()
            .and_then(|value| value.get("running").and_then(Value::as_bool))
            .unwrap_or(false)
    }

    /// Record a clean shutdown by clearing the active-run marker while keeping
    /// crash history, safe mode and opt-out. Missing or unusable state is a no-op.
    pub fn mark_clean(&self) -> Result<(), String> {
        let _guard = lock();
        let path = self.path();
        let Some(envelope) = Self::read_state(&path) else {
            return Ok(());
        };
        let Ok(mut state) = serde_json::from_str::<Value>(&envelope.state) else {
            return Ok(());
        };
        if !state
            .get("running")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Ok(());
        }
        state["running"] = Value::Bool(false);
        let json =
            serde_json::to_string(&state).map_err(|e| format!("serialize recovery state: {e}"))?;
        Self::write_state(&path, &json)
    }

    /// Full reset: remove the persisted state and any leftover temp files.
    /// Idempotent. Unlike [`Self::mark_clean`], this also drops safe mode.
    pub fn clear(&self) -> Result<(), String> {
        let _guard = lock();
        let path = self.path();
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("remove {}: {e}", path.display())),
        }
        Self::remove_temps(&self.root, &path, None);
        Ok(())
    }

    /// Remove stale artefacts: orphaned temp files older than
    /// [`STALE_TEMP_AGE_SECS`] and snapshot data older than
    /// [`SNAPSHOT_MAX_AGE_SECS`]. Returns the number of items removed.
    pub fn cleanup_stale(&self, now: i64) -> Result<usize, String> {
        let _guard = lock();
        let path = self.path();
        let mut removed = Self::remove_temps(&self.root, &path, Some(now));

        let Some(envelope) = Self::read_state(&path) else {
            return Ok(removed);
        };
        let Ok(mut state) = serde_json::from_str::<Value>(&envelope.state) else {
            return Ok(removed);
        };
        let stale = state
            .get("snapshot")
            .and_then(|snapshot| snapshot.get("saved_at"))
            .and_then(Value::as_i64)
            .is_some_and(|saved_at| {
                saved_at >= 0 && now.saturating_sub(saved_at) > SNAPSHOT_MAX_AGE_SECS
            });
        if stale {
            state["snapshot"] = Value::Null;
            removed += 1;
            let json = serde_json::to_string(&state)
                .map_err(|e| format!("serialize recovery state: {e}"))?;
            Self::write_state(&path, &json)?;
        }
        Ok(removed)
    }

    /// Read a bounded versioned envelope, or `None` for any unusable file.
    fn read_state(path: &Path) -> Option<Envelope> {
        let file = File::open(path).ok()?;
        let mut bytes = Vec::new();
        file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return None;
        }
        let envelope: Envelope = serde_json::from_slice(&bytes).ok()?;
        (envelope.version == FILE_VERSION).then_some(envelope)
    }

    /// Write the state to a sibling temp file, flush it, then rename into
    /// place. Readers never see a partial file and a failed replace leaves no
    /// temp behind.
    fn write_state(path: &Path, json: &str) -> Result<(), String> {
        let envelope = Envelope {
            version: FILE_VERSION,
            state: json.to_owned(),
        };
        let bytes = serde_json::to_vec(&envelope)
            .map_err(|e| format!("serialize recovery envelope: {e}"))?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(format!("recovery state exceeds {MAX_FILE_BYTES} bytes"));
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create recovery directory {}: {e}", parent.display()))?;
        }
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(format!(
            ".tmp-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let tmp = path.with_file_name(name);
        let result = (|| -> Result<(), String> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .map_err(|e| format!("open temp file {}: {e}", tmp.display()))?;
            file.write_all(&bytes)
                .map_err(|e| format!("write temp file: {e}"))?;
            file.sync_all()
                .map_err(|e| format!("flush temp file: {e}"))?;
            drop(file);
            fs::rename(&tmp, path).map_err(|e| format!("replace {}: {e}", path.display()))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    /// Delete temp files for `path`; `None` means all ages, `Some(now)` means
    /// older than [`STALE_TEMP_AGE_SECS`]. I/O failures are ignored (fail open).
    fn remove_temps(root: &Path, path: &Path, now: Option<i64>) -> usize {
        let Some(name) = path.file_name() else {
            return 0;
        };
        let prefix = format!("{}.tmp-", name.to_string_lossy());
        let Ok(entries) = fs::read_dir(root) else {
            return 0;
        };
        let mut removed = 0;
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            if !file_name.to_string_lossy().starts_with(&prefix) {
                continue;
            }
            let stale = match now {
                None => true,
                Some(now) => entry
                    .metadata()
                    .ok()
                    .and_then(|metadata| metadata.modified().ok())
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|age| now.saturating_sub(age.as_secs() as i64) > STALE_TEMP_AGE_SECS)
                    .unwrap_or(false),
            };
            if stale && fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
        }
        removed
    }
}

impl RecoveryStore for FileRecoveryStore {
    fn load(&self) -> Option<String> {
        let _guard = lock();
        Self::read_state(&self.path()).map(|envelope| envelope.state)
    }

    fn save(&self, json: &str) -> Result<(), String> {
        let _guard = lock();
        Self::write_state(&self.path(), json)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::SystemTime;

    use super::*;
    use crate::crash_recovery::{PlaybackEngine, Recovery, RecoveryDecision, RecoverySnapshot};
    use crate::playlist_io::QueueSnapshot;
    use serde_json::json;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nova-crash-store-test-{}-{label}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn envelope(version: u32, state: &str) -> String {
        serde_json::to_string(&Envelope {
            version,
            state: state.to_owned(),
        })
        .unwrap()
    }

    fn now_secs() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64
    }

    fn temp_files(root: &Path) -> Vec<PathBuf> {
        let prefix = format!("{FILE_NAME}.tmp-");
        fs::read_dir(root)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(&prefix))
            })
            .collect()
    }

    fn snapshot(saved_at: i64) -> RecoverySnapshot {
        RecoverySnapshot {
            queue: QueueSnapshot::new(vec![PathBuf::from("a.mp4")], 0, 12.0, 1.0),
            media_key: "a.mp4".to_owned(),
            position: 12.0,
            speed: 1.0,
            engine: PlaybackEngine::Native,
            saved_at,
        }
    }

    fn state_with_snapshot(saved_at: i64) -> String {
        json!({
            "version": 1,
            "running": true,
            "unclean_exit": true,
            "crashes": [100],
            "opt_out": false,
            "safe_mode": null,
            "snapshot": {
                "version": 1,
                "items": ["a.mp4"],
                "current_index": 0,
                "position": 1.0,
                "speed": 1.0,
                "media_key": "a.mp4",
                "engine": "Native",
                "saved_at": saved_at
            }
        })
        .to_string()
    }

    #[test]
    fn roundtrip_preserves_state_and_drives_recovery() {
        let root = temp_dir("roundtrip");
        let store = FileRecoveryStore::new(&root);
        let state = r#"{"version":1,"running":true,"crashes":[],"snapshot":null}"#;
        assert!(!store.exists());
        store.save(state).unwrap();
        assert!(store.exists());
        assert_eq!(store.load().as_deref(), Some(state));

        {
            let mut recovery = Recovery::load(FileRecoveryStore::new(&root));
            recovery.begin_session(1000).unwrap();
            recovery.save_snapshot(&snapshot(1000), 1000).unwrap();
        }
        let mut recovery = Recovery::load(FileRecoveryStore::new(&root));
        assert!(recovery.begin_session(2000).unwrap().previous_unclean);
        assert!(matches!(
            recovery.decision(2000),
            RecoveryDecision::Restore(_)
        ));
        recovery.end_session(2001).unwrap();
        assert!(!FileRecoveryStore::new(&root).was_unclean());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn corrupt_json_loads_as_none() {
        let root = temp_dir("corrupt");
        fs::write(root.join(FILE_NAME), "{not json").unwrap();
        let store = FileRecoveryStore::new(&root);
        assert_eq!(store.load(), None);
        assert!(!store.was_unclean());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn truncated_write_loads_as_none() {
        let root = temp_dir("partial");
        let full = envelope(FILE_VERSION, "{}");
        fs::write(root.join(FILE_NAME), &full[..full.len() / 2]).unwrap();
        assert_eq!(FileRecoveryStore::new(&root).load(), None);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn oversized_file_and_save_are_rejected() {
        let root = temp_dir("oversized");
        fs::write(
            root.join(FILE_NAME),
            vec![b'x'; MAX_FILE_BYTES as usize + 1],
        )
        .unwrap();
        let store = FileRecoveryStore::new(&root);
        assert_eq!(store.load(), None);
        assert!(store
            .save(&"a".repeat(MAX_FILE_BYTES as usize + 1))
            .is_err());
        assert!(temp_files(&root).is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn unknown_version_loads_as_none() {
        let root = temp_dir("version");
        fs::write(
            root.join(FILE_NAME),
            envelope(FILE_VERSION + 1, r#"{"version":1,"running":true}"#),
        )
        .unwrap();
        let store = FileRecoveryStore::new(&root);
        assert_eq!(store.load(), None);
        assert!(!store.was_unclean());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn failed_overwrite_leaves_no_temp_file() {
        let root = temp_dir("atomic-fail");
        fs::create_dir(root.join(FILE_NAME)).unwrap();
        let store = FileRecoveryStore::new(&root);
        assert!(store.save("{}").is_err());
        assert!(temp_files(&root).is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn clean_shutdown_marker_lifecycle_preserves_other_state() {
        let root = temp_dir("marker");
        let store = FileRecoveryStore::new(&root);
        assert!(!store.was_unclean());
        store
            .save(
                r#"{"version":1,"running":true,"crashes":[100],"safe_mode":{"force_native":true},"snapshot":null}"#,
            )
            .unwrap();
        assert!(store.was_unclean());
        store.mark_clean().unwrap();
        assert!(!store.was_unclean());
        let value: Value = serde_json::from_str(&store.load().unwrap()).unwrap();
        assert_eq!(value["crashes"], json!([100]));
        assert_eq!(value["safe_mode"]["force_native"], json!(true));
        store.clear().unwrap();
        assert!(!store.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn clear_is_idempotent_and_removes_temps() {
        let root = temp_dir("clear");
        let store = FileRecoveryStore::new(&root);
        store.save("{}").unwrap();
        fs::write(root.join(format!("{FILE_NAME}.tmp-stale")), "x").unwrap();
        assert!(store.exists());
        store.clear().unwrap();
        assert!(!store.exists());
        assert_eq!(store.load(), None);
        assert!(temp_files(&root).is_empty());
        store.clear().unwrap();
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn stale_temps_and_snapshots_are_pruned_by_age() {
        let root = temp_dir("stale");
        let store = FileRecoveryStore::new(&root);
        let now = now_secs();

        let old_temp = root.join(format!("{FILE_NAME}.tmp-1-1"));
        fs::write(&old_temp, "partial").unwrap();
        assert_eq!(
            store.cleanup_stale(now + STALE_TEMP_AGE_SECS + 10).unwrap(),
            1
        );
        assert!(!old_temp.exists());
        let new_temp = root.join(format!("{FILE_NAME}.tmp-1-2"));
        fs::write(&new_temp, "partial").unwrap();
        assert_eq!(store.cleanup_stale(now).unwrap(), 0);
        assert!(new_temp.exists());

        store.save(&state_with_snapshot(now)).unwrap();
        assert_eq!(store.cleanup_stale(now).unwrap(), 0);
        assert!(store.load().unwrap().contains("a.mp4"));

        store
            .save(&state_with_snapshot(now - SNAPSHOT_MAX_AGE_SECS - 10))
            .unwrap();
        assert!(store.was_unclean());
        assert_eq!(store.cleanup_stale(now).unwrap(), 1);
        let value: Value = serde_json::from_str(&store.load().unwrap()).unwrap();
        assert!(value["snapshot"].is_null());
        assert_eq!(value["crashes"], json!([100]), "other state is preserved");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn missing_directory_is_created_on_save() {
        let base = temp_dir("mkdir");
        let root = base.join("nested").join("deep");
        let store = FileRecoveryStore::new(&root);
        assert!(!root.exists());
        store.save("{}").unwrap();
        assert!(root.exists());
        assert_eq!(store.load().as_deref(), Some("{}"));
        fs::remove_dir_all(&base).unwrap();
    }
}

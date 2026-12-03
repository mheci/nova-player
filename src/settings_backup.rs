//! UI-free before-save backup, rotation and restore model for `settings.json`.
//!
//! Planning is pure apart from read-only file inspection: [`plan_before_save`]
//! decides what to copy, what to delete and whether the source is valid. The
//! host then calls [`execute_backup`]. Restore follows the same split via
//! [`plan_restore`] / [`execute_restore`]; it validates candidates with
//! [`settings_migration`] and always copies the current file aside first.
//! A backup is a full copy of `settings.json`, so the keymap
//! (`keyboard_overrides`) and recents (`recent_commands`, `recent_files`) travel
//! with it. No GPUI types appear here.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use crate::library_backup::BackupClock;
use crate::settings::Settings;
use crate::settings_migration::{self, Change};
use crate::update_install::sha256_hex;

/// Keep five historical snapshots by default.
pub const DEFAULT_MAX_BACKUPS: usize = 5;
/// Retention is bounded: at least the newest backup is always kept.
pub const MAX_BACKUPS: usize = 64;
const BACKUP_PREFIX: &str = "settings-";
const BACKUP_SUFFIX: &str = ".json.bak";
const STAMP_DIGITS: usize = 15;
const BACKUP_NAME_LEN: usize = BACKUP_PREFIX.len() + STAMP_DIGITS + BACKUP_SUFFIX.len();
/// Give up re-stamping after this many existing files with the same second.
const MAX_STAMP_BUMPS: u64 = 64;

pub type Result<T> = std::result::Result<T, String>;

/// Host-persisted policy. `max_backups` is clamped so a bad config cannot keep
/// an unbounded number of files or delete the newest snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackupPolicy {
    pub max_backups: usize,
}

impl Default for BackupPolicy {
    fn default() -> Self {
        Self {
            max_backups: DEFAULT_MAX_BACKUPS,
        }
    }
}

impl BackupPolicy {
    pub fn normalized(mut self) -> Self {
        self.max_backups = self.max_backups.clamp(1, MAX_BACKUPS);
        self
    }
}

/// Whether a planned backup needs an actual copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackupAction {
    Create,
    /// The current content already matches the newest valid backup.
    Identical,
}

/// User-data fields carried by the full-file snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SnapshotFields {
    pub keymap: bool,
    pub recents: bool,
}

/// A before-save copy plus the deletions that make room for it. Nothing is
/// written until [`execute_backup`] runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupPlan {
    pub source: PathBuf,
    pub backup_dir: PathBuf,
    /// `None` when the content is identical to the newest backup.
    pub destination: Option<PathBuf>,
    pub action: BackupAction,
    pub sha256: String,
    /// Oldest-first paths to remove after a successful copy.
    pub rotate: Vec<PathBuf>,
    pub includes: SnapshotFields,
    /// False when the current file is corrupt or from a future schema.
    pub current_valid: bool,
}

/// A backup that parses, migrates and deserializes into current `Settings`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupInfo {
    pub path: PathBuf,
    pub sha256: String,
    pub schema_version: u32,
}

/// Dry-run description of a restore, before any file is replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreDiff {
    pub current_sha256: Option<String>,
    pub backup_sha256: String,
    /// Changes `settings_migration` would apply to the candidate.
    pub changes: Vec<Change>,
}

impl RestoreDiff {
    pub fn would_change(&self) -> bool {
        self.current_sha256.as_deref() != Some(self.backup_sha256.as_str())
    }
}

/// Restore the newest valid backup, keeping the current file as a safety copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePlan {
    pub current: PathBuf,
    pub backup_dir: PathBuf,
    /// `None` when no valid backup exists; [`execute_restore`] then refuses.
    pub source: Option<PathBuf>,
    /// Name of the copy of the current file, made before the restore.
    pub safety_copy: Option<PathBuf>,
    pub diff: Option<RestoreDiff>,
}

/// Lexical containment of a direct child. Symlink escapes are the host's job.
pub fn contained_in(dir: &Path, path: &Path) -> bool {
    !dir.as_os_str().is_empty()
        && path.strip_prefix(dir).is_ok_and(|relative| {
            !relative.as_os_str().is_empty()
                && relative
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
        })
}

/// Plan a copy of the current settings before the host saves new settings.
/// Reads the source and the backup directory, but writes nothing.
pub fn plan_before_save(
    source: &Path,
    backup_dir: &Path,
    policy: &BackupPolicy,
    now: BackupClock,
) -> Result<BackupPlan> {
    if backup_dir.as_os_str().is_empty() {
        return Err("settings backup directory is empty".into());
    }
    let bytes =
        fs::read(source).map_err(|e| format!("read settings at {}: {e}", source.display()))?;
    let hash = sha256_hex(&bytes);
    let text = String::from_utf8(bytes).ok();
    let current_valid = text
        .as_deref()
        .and_then(|text| read_valid_text(text).ok())
        .is_some();
    let includes = text.as_deref().map(snapshot_fields).unwrap_or_default();

    let existing = list_backups(backup_dir);
    let newest_valid_hash = existing
        .iter()
        .rev()
        .filter_map(|(_, path)| {
            let bytes = fs::read(path).ok()?;
            let text = String::from_utf8(bytes.clone()).ok()?;
            read_valid_text(&text).ok()?;
            Some(sha256_hex(&bytes))
        })
        .next();
    // Skip an identical snapshot only while there is room in the retention
    // window; once the window is full we still rotate (creating a fresh copy)
    // so retention is enforced and the newest backup is never stranded.
    let at_retention_limit = existing.len() >= policy.normalized().max_backups;
    if newest_valid_hash.as_deref() == Some(hash.as_str()) && !at_retention_limit {
        return Ok(BackupPlan {
            source: source.to_path_buf(),
            backup_dir: backup_dir.to_path_buf(),
            destination: None,
            action: BackupAction::Identical,
            sha256: hash,
            rotate: Vec::new(),
            includes,
            current_valid,
        });
    }

    let Some(destination) = unique_destination(backup_dir, now.unix_secs) else {
        return Err("could not derive an unused settings backup name".into());
    };
    let keep = policy.normalized().max_backups - 1;
    let excess = existing.len().saturating_sub(keep);
    let rotate = existing
        .into_iter()
        .take(excess)
        .map(|(_, path)| path)
        .collect();
    Ok(BackupPlan {
        source: source.to_path_buf(),
        backup_dir: backup_dir.to_path_buf(),
        destination: Some(destination),
        action: BackupAction::Create,
        sha256: hash,
        rotate,
        includes,
        current_valid,
    })
}

/// Perform the planned copy atomically, then rotate the old backups. Paths in
/// a caller-supplied plan are rechecked against the backup directory.
pub fn execute_backup(plan: &BackupPlan) -> Result<()> {
    let Some(destination) = &plan.destination else {
        return Ok(());
    };
    if !is_backup_name(&file_name(destination)?) || !contained_in(&plan.backup_dir, destination) {
        return Err("backup destination escapes the backup directory".into());
    }
    let bytes = fs::read(&plan.source)
        .map_err(|e| format!("read settings at {}: {e}", plan.source.display()))?;
    atomic_write(destination, &bytes)?;
    for path in &plan.rotate {
        if !is_backup_name(&file_name(path)?) || !contained_in(&plan.backup_dir, path) {
            return Err("rotation target escapes the backup directory".into());
        }
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("delete backup {}: {e}", path.display())),
        }
    }
    Ok(())
}

/// Valid backups, oldest first. Corrupt, future-schema and malformed files are
/// skipped rather than offered to the user as recovery points.
pub fn valid_backups(backup_dir: &Path) -> Vec<BackupInfo> {
    list_backups(backup_dir)
        .into_iter()
        .filter_map(|(_, path)| {
            let bytes = fs::read(&path).ok()?;
            let text = String::from_utf8(bytes.clone()).ok()?;
            let settings = read_valid_text(&text).ok()?;
            Some(BackupInfo {
                path,
                sha256: sha256_hex(&bytes),
                schema_version: settings.schema_version,
            })
        })
        .collect()
}

/// Backups to offer when the current settings file is unusable or missing.
/// An empty list means the current file is fine.
pub fn recovery_candidates(current: &Path, backup_dir: &Path) -> Vec<BackupInfo> {
    if fs::read(current)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| read_valid_text(&text).ok())
        .is_some()
    {
        return Vec::new();
    }
    valid_backups(backup_dir).into_iter().rev().collect()
}

/// Dry-run diff of a candidate against the current file. Reads only.
pub fn diff_backup(current: &Path, backup: &Path) -> Result<RestoreDiff> {
    let bytes =
        fs::read(backup).map_err(|e| format!("read backup at {}: {e}", backup.display()))?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|e| format!("backup {} is not UTF-8: {e}", backup.display()))?;
    let report = settings_migration::dry_run(text).map_err(|e| e.to_string())?;
    Ok(RestoreDiff {
        current_sha256: fs::read(current).ok().map(|bytes| sha256_hex(&bytes)),
        backup_sha256: sha256_hex(&bytes),
        changes: report.changes,
    })
}

/// Select the newest valid backup, include its dry-run diff and reserve a
/// safety-copy name. Nothing is written until [`execute_restore`] runs.
pub fn plan_restore(current: &Path, backup_dir: &Path, now: BackupClock) -> Result<RestorePlan> {
    if backup_dir.as_os_str().is_empty() {
        return Err("settings backup directory is empty".into());
    }
    let newest = valid_backups(backup_dir).pop();
    let source = newest.as_ref().map(|info| info.path.clone());
    let diff = source
        .as_ref()
        .map(|path| diff_backup(current, path))
        .transpose()?;
    let safety_copy = current
        .exists()
        .then(|| unique_destination(backup_dir, now.unix_secs))
        .flatten();
    Ok(RestorePlan {
        current: current.to_path_buf(),
        backup_dir: backup_dir.to_path_buf(),
        source,
        safety_copy,
        diff,
    })
}

/// Copy the current settings aside (when present), then restore the chosen
/// backup over it. Refuses to overwrite a current file without a safety copy.
pub fn execute_restore(plan: &RestorePlan) -> Result<()> {
    let Some(source) = &plan.source else {
        return Err("no valid settings backup to restore".into());
    };
    if !is_backup_name(&file_name(source)?) || !contained_in(&plan.backup_dir, source) {
        return Err("restore source escapes the backup directory".into());
    }
    if let Some(safety) = &plan.safety_copy {
        if !is_backup_name(&file_name(safety)?) || !contained_in(&plan.backup_dir, safety) {
            return Err("safety copy escapes the backup directory".into());
        }
        let bytes = fs::read(&plan.current)
            .map_err(|e| format!("read settings at {}: {e}", plan.current.display()))?;
        atomic_write(safety, &bytes)?;
    } else if plan.current.exists() {
        return Err("refusing to replace settings without a safety copy".into());
    }
    let bytes =
        fs::read(source).map_err(|e| format!("read backup at {}: {e}", source.display()))?;
    atomic_write(&plan.current, &bytes)
}

fn read_valid_text(text: &str) -> Result<Settings> {
    let migrated = settings_migration::migrate(text).map_err(|e| e.to_string())?;
    serde_json::from_str(&migrated.json).map_err(|e| format!("invalid settings fields: {e}"))
}

fn snapshot_fields(text: &str) -> SnapshotFields {
    let value: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let has = |key: &str| {
        value
            .as_object()
            .is_some_and(|object| object.contains_key(key))
    };
    SnapshotFields {
        keymap: has("keyboard_overrides"),
        recents: has("recent_commands") || has("recent_files"),
    }
}

fn file_name(path: &Path) -> Result<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .ok_or_else(|| format!("invalid backup path {}", path.display()))
}

fn contained_name(dir: &Path, name: &str) -> Option<PathBuf> {
    let mut parts = Path::new(name).components();
    matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(_)), None)
    )
    .then(|| dir.join(name))
}

fn is_backup_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == BACKUP_NAME_LEN
        && name.starts_with(BACKUP_PREFIX)
        && name.ends_with(BACKUP_SUFFIX)
        && bytes[BACKUP_PREFIX.len() + 8] == b'-'
        && bytes[BACKUP_PREFIX.len()..BACKUP_PREFIX.len() + 8]
            .iter()
            .chain(&bytes[BACKUP_PREFIX.len() + 9..BACKUP_PREFIX.len() + STAMP_DIGITS])
            .all(|byte| byte.is_ascii_digit())
}

/// Fixed-width names sort chronologically. Non-files and lookalikes are ignored.
fn list_backups(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_backup_name(name))
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let path = dir.join(&name);
            (name, path)
        })
        .collect()
}

fn unique_destination(dir: &Path, mut secs: u64) -> Option<PathBuf> {
    for _ in 0..MAX_STAMP_BUMPS {
        let name = format!("{BACKUP_PREFIX}{}.json.bak", stamp_name(secs));
        let path = contained_name(dir, &name)?;
        if !path.exists() {
            return Some(path);
        }
        secs = secs.saturating_add(1);
    }
    None
}

/// Write a sibling temp file, flush it, then rename it into place.
fn atomic_write(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| format!("backup path has no parent: {}", target.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("create backup directory {}: {e}", parent.display()))?;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut name = file_name(target)?;
    name.push_str(&format!(
        ".tmp-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = target.with_file_name(name);
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("open temp file {}: {e}", tmp.display()))?;
        file.write_all(bytes)
            .map_err(|e| format!("write temp file: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("flush temp file: {e}"))?;
        drop(file);
        fs::rename(&tmp, target).map_err(|e| format!("replace {}: {e}", target.display()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Convert Unix seconds to a UTC `YYYYMMDD-HHMMSS` stamp without a date crate.
fn stamp_name(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let seconds_of_day = unix_secs % 86_400;
    // Howard Hinnant's civil_from_days, shifted to the Unix epoch.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    let year = year + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        seconds_of_day / 3_600,
        (seconds_of_day / 60) % 60,
        seconds_of_day % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    const T0: u64 = 1_700_000_000;
    const T0_STAMP: &str = "20231114-221320";

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "nova-settings-backup-test-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn settings(&self) -> PathBuf {
            self.path.join("settings.json")
        }

        fn backups(&self) -> PathBuf {
            self.path.join("backups")
        }

        fn write_settings(&self, json: &str) {
            fs::write(self.settings(), json).unwrap();
        }

        fn backup_at(&self, stamp: &str, json: &str) -> PathBuf {
            let path = self.backups().join(format!("settings-{stamp}.json.bak"));
            fs::create_dir_all(self.backups()).unwrap();
            fs::write(&path, json).unwrap();
            path
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(self.backups())
                .unwrap()
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn rich_settings() -> String {
        let mut settings = Settings {
            volume: 0.42,
            ..Settings::default()
        };
        settings
            .keyboard_overrides
            .insert("quit".into(), vec!["Ctrl+Q".into()]);
        settings.push_recent_command("action:open");
        settings.push_recent_file("C:\\videos\\a.mkv");
        serde_json::to_string(&settings).unwrap()
    }

    fn clock() -> BackupClock {
        BackupClock::new(T0)
    }

    #[test]
    fn backup_creation_uses_timestamped_name_and_includes_keymap_and_recents() {
        let dir = TempDir::new("create");
        let json = rich_settings();
        dir.write_settings(&json);
        let plan = plan_before_save(
            &dir.settings(),
            &dir.backups(),
            &BackupPolicy::default(),
            clock(),
        )
        .unwrap();
        assert_eq!(plan.action, BackupAction::Create);
        assert!(plan.current_valid);
        assert_eq!(
            plan.destination
                .as_ref()
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap(),
            format!("settings-{T0_STAMP}.json.bak").as_str()
        );
        assert_eq!(
            plan.includes,
            SnapshotFields {
                keymap: true,
                recents: true
            }
        );
        assert!(plan.rotate.is_empty());
        execute_backup(&plan).unwrap();
        assert_eq!(fs::read_to_string(plan.destination.unwrap()).unwrap(), json);
        assert_eq!(fs::read_to_string(dir.settings()).unwrap(), json);
        assert!(
            dir.names().iter().all(|name| !name.contains(".tmp-")),
            "no temp leftovers"
        );
    }

    #[test]
    fn identical_content_is_skipped_and_a_change_creates_a_new_backup() {
        let dir = TempDir::new("identical");
        dir.write_settings(&rich_settings());
        let first = plan_before_save(
            &dir.settings(),
            &dir.backups(),
            &BackupPolicy::default(),
            clock(),
        )
        .unwrap();
        execute_backup(&first).unwrap();

        let again = plan_before_save(
            &dir.settings(),
            &dir.backups(),
            &BackupPolicy::default(),
            BackupClock::new(T0 + 10),
        )
        .unwrap();
        assert_eq!(again.action, BackupAction::Identical);
        assert_eq!(again.destination, None);
        execute_backup(&again).unwrap();
        assert_eq!(dir.names().len(), 1);

        dir.write_settings(
            &serde_json::to_string(&Settings {
                volume: 0.9,
                ..Settings::default()
            })
            .unwrap(),
        );
        let changed = plan_before_save(
            &dir.settings(),
            &dir.backups(),
            &BackupPolicy::default(),
            BackupClock::new(T0 + 20),
        )
        .unwrap();
        assert_eq!(changed.action, BackupAction::Create);
        execute_backup(&changed).unwrap();
        assert_eq!(dir.names().len(), 2);
    }

    #[test]
    fn rotation_deletes_oldest_backups_and_bounds_are_clamped() {
        let dir = TempDir::new("rotation");
        dir.write_settings(&rich_settings());
        for stamp in [
            "20230101-000000",
            "20230102-000000",
            "20230103-000000",
            "20230104-000000",
            "20230105-000000",
        ] {
            dir.backup_at(stamp, &rich_settings());
        }
        fs::write(dir.backups().join("notes.txt"), b"keep").unwrap();
        fs::write(
            dir.backups().join("settings-20230106-00000.json.bak"),
            b"lookalike",
        )
        .unwrap();

        let plan = plan_before_save(
            &dir.settings(),
            &dir.backups(),
            &BackupPolicy { max_backups: 2 },
            clock(),
        )
        .unwrap();
        execute_backup(&plan).unwrap();
        assert_eq!(dir.names().len(), 2 + 2, "two backups plus two non-backups");
        assert!(dir
            .names()
            .iter()
            .any(|name| name == "settings-20230105-000000.json.bak"));
        assert!(!dir
            .names()
            .iter()
            .any(|name| name == "settings-20230101-000000.json.bak"));

        let tight = BackupPolicy { max_backups: 0 }.normalized();
        let loose = BackupPolicy {
            max_backups: usize::MAX,
        }
        .normalized();
        assert_eq!(tight.max_backups, 1);
        assert_eq!(loose.max_backups, MAX_BACKUPS);
        let bounded = TempDir::new("bounds");
        bounded.write_settings(&rich_settings());
        bounded.backup_at("20230101-000000", &rich_settings());
        let one = plan_before_save(
            &bounded.settings(),
            &bounded.backups(),
            &BackupPolicy { max_backups: 0 },
            clock(),
        )
        .unwrap();
        assert_eq!(
            one.rotate.len(),
            1,
            "the newest backup is never rotated out"
        );
    }

    #[test]
    fn corrupt_current_is_flagged_and_recovery_lists_only_valid_backups() {
        let dir = TempDir::new("corrupt");
        dir.write_settings("{ not json");
        let good = dir.backup_at("20230102-000000", &rich_settings());
        dir.backup_at("20230103-000000", "{ broken backup");
        let plan = plan_before_save(
            &dir.settings(),
            &dir.backups(),
            &BackupPolicy::default(),
            clock(),
        )
        .unwrap();
        assert!(!plan.current_valid);
        assert_eq!(plan.includes, SnapshotFields::default());
        let candidates = recovery_candidates(&dir.settings(), &dir.backups());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].path, good);
        assert_eq!(candidates[0].sha256, sha256_hex(rich_settings().as_bytes()));

        dir.write_settings(&rich_settings());
        assert!(recovery_candidates(&dir.settings(), &dir.backups()).is_empty());
    }

    #[test]
    fn restore_selects_newest_valid_backup_and_saves_current_first() {
        let dir = TempDir::new("restore");
        let current = rich_settings();
        dir.write_settings(&current);
        dir.backup_at("20230101-000000", r#"{"volume":0.1}"#);
        let newest = dir.backup_at("20230102-000000", &rich_settings());

        let plan = plan_restore(&dir.settings(), &dir.backups(), clock()).unwrap();
        assert_eq!(plan.source, Some(newest.clone()));
        assert_eq!(
            plan.safety_copy
                .as_ref()
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap(),
            format!("settings-{T0_STAMP}.json.bak").as_str()
        );
        assert!(!plan.diff.as_ref().unwrap().would_change());
        execute_restore(&plan).unwrap();

        assert_eq!(fs::read_to_string(dir.settings()).unwrap(), current);
        assert_eq!(
            fs::read_to_string(plan.safety_copy.unwrap()).unwrap(),
            current
        );
        let restored: Settings =
            serde_json::from_str(&fs::read_to_string(dir.settings()).unwrap()).unwrap();
        assert_eq!(
            restored.keyboard_overrides.get("quit"),
            Some(&vec!["Ctrl+Q".to_owned()])
        );
        assert_eq!(restored.recent_files, ["C:\\videos\\a.mkv"]);
    }

    #[test]
    fn restore_applies_an_older_backup_and_reports_migration_diff() {
        let dir = TempDir::new("restore-old");
        dir.write_settings(&rich_settings());
        let legacy =
            r#"{"volume":0.7,"resume_positions":{"a.mkv":"12.5"},"native":{"--vo":"gpu"}}"#;
        let chosen = dir.backup_at("20230101-000000", legacy);
        dir.backup_at("20230102-000000", r#"{"schema_version":99}"#);
        dir.backup_at("20230103-000000", "{ not json");

        let plan = plan_restore(&dir.settings(), &dir.backups(), clock()).unwrap();
        assert_eq!(plan.source, Some(chosen));
        let diff = plan.diff.as_ref().unwrap();
        assert!(diff.would_change());
        assert!(diff
            .changes
            .iter()
            .any(|change| change.step == "resume_positions"));
        execute_restore(&plan).unwrap();
        assert_eq!(fs::read_to_string(dir.settings()).unwrap(), legacy);
    }

    #[test]
    fn no_valid_backup_means_no_restore_and_no_overwrite() {
        let dir = TempDir::new("no-valid");
        dir.write_settings(&rich_settings());
        dir.backup_at("20230101-000000", "{ broken");
        let plan = plan_restore(&dir.settings(), &dir.backups(), clock()).unwrap();
        assert_eq!(plan.source, None);
        assert_eq!(plan.diff, None);
        assert!(execute_restore(&plan).is_err());
        assert_eq!(fs::read_to_string(dir.settings()).unwrap(), rich_settings());
    }

    #[test]
    fn paths_stay_inside_the_backup_directory() {
        let dir = TempDir::new("containment");
        dir.write_settings(&rich_settings());
        let backup_dir = dir.backups();
        let outside = dir.path().join("outside.txt");
        fs::write(&outside, b"keep").unwrap();

        assert!(contained_in(
            &backup_dir,
            &backup_dir.join("settings-20231114-221320.json.bak")
        ));
        assert!(!contained_in(
            &backup_dir,
            &dir.path().join("../outside.txt")
        ));
        assert!(!contained_in(
            &backup_dir,
            Path::new(r"C:\elsewhere\settings.json")
        ));
        assert!(!contained_in(Path::new(""), &backup_dir.join("x")));
        assert!(plan_before_save(
            &dir.settings(),
            Path::new(""),
            &BackupPolicy::default(),
            clock(),
        )
        .is_err());

        let mut plan = plan_before_save(
            &dir.settings(),
            &backup_dir,
            &BackupPolicy::default(),
            clock(),
        )
        .unwrap();
        plan.rotate.push(outside.clone());
        assert!(execute_backup(&plan).is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
    }
}

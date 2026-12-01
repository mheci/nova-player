//! UI-, network- and database-free garbage collection for the shared cache.
//!
//! [`ArtworkCache`] and [`ThumbnailService`] both write flat files into one
//! root, so this module scans that root only: it never follows a path from a
//! cache key back to a media file, and it never leaves the root. Planning is
//! separated from execution so a caller can show the candidate list for
//! confirmation. Execution moves files into a trash directory inside the same
//! root (an atomic same-volume rename) and keeps them there until `purge`,
//! leaving a rollback window.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::artwork::ArtworkKey;
use crate::thumbnail_service::{ThumbnailFormat, ThumbnailKey};

/// Default budget for the whole cache (512 MiB).
pub const DEFAULT_MAX_BYTES: u64 = 512 * 1024 * 1024;
/// Default age after which an entry is stale (90 days).
pub const DEFAULT_MAX_AGE: Duration = Duration::from_secs(90 * 24 * 60 * 60);
/// Default maximum deletions per plan.
pub const DEFAULT_BATCH_LIMIT: usize = 256;

const TRASH_DIR: &str = ".nova-gc-trash";
const CACHE_EXTENSIONS: [&str; 3] = ["png", "jpg", "webp"];
const AGE_CUTOFFS: [Duration; 4] = [
    Duration::from_secs(24 * 60 * 60),
    Duration::from_secs(7 * 24 * 60 * 60),
    Duration::from_secs(30 * 24 * 60 * 60),
    Duration::from_secs(90 * 24 * 60 * 60),
];
static NEXT_PLAN: AtomicU64 = AtomicU64::new(0);

/// A recognized file in the cache root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheFileKind {
    /// Completed entry written by the artwork or thumbnail cache.
    Entry,
    /// Abandoned write left behind by either cache's atomic-write helper.
    Temp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheEntry {
    pub path: PathBuf,
    pub bytes: u64,
    pub modified: SystemTime,
    pub kind: CacheFileKind,
}

/// One age bucket. `younger_than: None` holds files at or above the last cutoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AgeBucket {
    pub younger_than: Option<Duration>,
    pub files: usize,
    pub bytes: u64,
}

/// Totals from a scan, including counts and bytes per age bucket.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheReport {
    pub total_files: usize,
    pub total_bytes: u64,
    pub temp_files: usize,
    pub temp_bytes: u64,
    pub buckets: Vec<AgeBucket>,
}

#[derive(Debug, Clone)]
pub struct GcScan {
    root: PathBuf,
    entries: Vec<CacheEntry>,
    report: CacheReport,
}

impl GcScan {
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn entries(&self) -> &[CacheEntry] {
        &self.entries
    }

    pub fn report(&self) -> &CacheReport {
        &self.report
    }
}

/// Why a file was selected, for the confirmation view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcReason {
    OrphanedTemp,
    TooOld,
    OverBudget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcDeletion {
    pub path: PathBuf,
    pub bytes: u64,
    pub modified: SystemTime,
    pub reason: GcReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcPlan {
    root: PathBuf,
    trash: PathBuf,
    deletions: Vec<GcDeletion>,
    pub report: CacheReport,
}

impl GcPlan {
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Same-volume staging directory used when this plan is executed.
    pub fn trash(&self) -> &Path {
        &self.trash
    }

    pub fn deletions(&self) -> &[GcDeletion] {
        &self.deletions
    }

    /// Let a caller uncheck individual files before confirming the plan.
    pub fn deletions_mut(&mut self) -> &mut Vec<GcDeletion> {
        &mut self.deletions
    }

    pub fn is_empty(&self) -> bool {
        self.deletions.is_empty()
    }

    pub fn bytes(&self) -> u64 {
        self.deletions
            .iter()
            .fold(0u64, |total, item| total.saturating_add(item.bytes))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcFailure {
    pub path: PathBuf,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcResult {
    pub files: usize,
    pub bytes: u64,
    pub failures: Vec<GcFailure>,
    pub note: String,
}

#[derive(Debug, Clone)]
pub struct GcPolicy {
    pub max_bytes: u64,
    pub max_age: Duration,
    pub batch_limit: usize,
    protected: HashSet<String>,
}

impl Default for GcPolicy {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            max_age: DEFAULT_MAX_AGE,
            batch_limit: DEFAULT_BATCH_LIMIT,
            protected: HashSet::new(),
        }
    }
}

impl GcPolicy {
    /// Keep this key's current artwork thumbnail, even if it is old or over budget.
    pub fn protect_artwork_key(&mut self, key: &ArtworkKey) {
        self.protected.insert(format!("{}.png", key.file_stem()));
    }

    /// Keep this key's current video thumbnail.
    pub fn protect_thumbnail_key(&mut self, key: &ThumbnailKey, format: ThumbnailFormat) {
        self.protected
            .insert(format!("{}.{}", key.as_str(), format.extension()));
    }

    /// Keep a cache file the caller already has a path for.
    pub fn protect_path(&mut self, path: &Path) {
        if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            self.protected.insert(name.to_owned());
        }
    }

    pub fn protects(&self, file_name: &str) -> bool {
        self.protected.contains(file_name)
    }
}

#[derive(Debug, Clone)]
pub struct ThumbnailGc {
    root: PathBuf,
    policy: GcPolicy,
}

impl ThumbnailGc {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            policy: GcPolicy::default(),
        }
    }

    pub fn with_policy(mut self, policy: GcPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn policy(&self) -> &GcPolicy {
        &self.policy
    }

    pub fn policy_mut(&mut self) -> &mut GcPolicy {
        &mut self.policy
    }

    /// Flat scan of the cache root. Missing roots are an empty cache.
    pub fn scan(&self) -> Result<GcScan, String> {
        let root = match fs::canonicalize(&self.root) {
            Ok(root) => root,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(GcScan {
                    root: self.root.clone(),
                    entries: Vec::new(),
                    report: empty_report(),
                })
            }
            Err(error) => {
                return Err(format!(
                    "open thumbnail cache {}: {error}",
                    self.root.display()
                ))
            }
        };
        if !root.is_dir() {
            return Err(format!(
                "thumbnail cache {} is not a directory",
                root.display()
            ));
        }

        let mut entries = Vec::new();
        let mut report = empty_report();
        for item in fs::read_dir(&root)
            .map_err(|error| format!("read thumbnail cache {}: {error}", root.display()))?
        {
            let item = item.map_err(|error| format!("read cache entry: {error}"))?;
            let Some(name) = item.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !safe_name(&name) {
                continue;
            }
            let path = item.path();
            if !contained(&root, &path) {
                continue;
            }
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !is_regular_file(&metadata) {
                continue;
            }
            let Some(kind) = classify(&name) else {
                continue;
            };
            let bytes = metadata.len();
            let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
            let age = age_of(modified);
            let bucket = report
                .buckets
                .iter_mut()
                .find(|bucket| bucket.younger_than.is_none_or(|limit| age < limit))
                .expect("age buckets end in an unbounded sentinel");
            bucket.files += 1;
            bucket.bytes = bucket.bytes.saturating_add(bytes);
            if kind == CacheFileKind::Temp {
                report.temp_files += 1;
                report.temp_bytes = report.temp_bytes.saturating_add(bytes);
            }
            entries.push(CacheEntry {
                path,
                bytes,
                modified,
                kind,
            });
        }
        report.total_files = entries.len();
        report.total_bytes = entries
            .iter()
            .fold(0u64, |total, entry| total.saturating_add(entry.bytes));
        Ok(GcScan {
            root,
            entries,
            report,
        })
    }

    /// Build a bounded, oldest-first deletion list without touching the filesystem.
    pub fn plan(&self) -> Result<GcPlan, String> {
        let scan = self.scan()?;
        let over_budget = scan.report.total_bytes > self.policy.max_bytes;
        let mut candidates: Vec<(&CacheEntry, bool)> = scan
            .entries
            .iter()
            .filter(|entry| {
                let Some(name) = entry.path.file_name().and_then(|name| name.to_str()) else {
                    return false;
                };
                if entry.kind == CacheFileKind::Temp {
                    return true;
                }
                !self.policy.protects(name)
                    && (age_of(entry.modified) > self.policy.max_age || over_budget)
            })
            .map(|entry| (entry, is_old(entry, self.policy.max_age)))
            .collect();
        candidates.sort_by(|left, right| {
            left.0
                .modified
                .cmp(&right.0.modified)
                .then_with(|| left.0.path.cmp(&right.0.path))
        });

        let mut remaining_old = candidates.iter().filter(|candidate| candidate.1).count();
        let mut remaining_temp = candidates
            .iter()
            .filter(|candidate| candidate.0.kind == CacheFileKind::Temp)
            .count();
        let mut running_bytes = scan.report.total_bytes;
        let mut deletions = Vec::new();
        for (entry, too_old) in candidates {
            if deletions.len() >= self.policy.batch_limit {
                break;
            }
            if running_bytes <= self.policy.max_bytes && remaining_old == 0 && remaining_temp == 0 {
                break;
            }
            let reason = match entry.kind {
                CacheFileKind::Temp => GcReason::OrphanedTemp,
                CacheFileKind::Entry if too_old => GcReason::TooOld,
                CacheFileKind::Entry => GcReason::OverBudget,
            };
            if too_old {
                remaining_old -= 1;
            }
            if entry.kind == CacheFileKind::Temp {
                remaining_temp -= 1;
            }
            running_bytes = running_bytes.saturating_sub(entry.bytes);
            deletions.push(GcDeletion {
                path: entry.path.clone(),
                bytes: entry.bytes,
                modified: entry.modified,
                reason,
            });
        }
        let trash = trash_path(&scan.root);
        Ok(GcPlan {
            root: scan.root,
            trash,
            deletions,
            report: scan.report,
        })
    }

    /// Move planned files into the same-volume trash directory. Reversible.
    pub fn execute(&self, plan: &GcPlan) -> Result<GcResult, String> {
        let root = self.validated_root(plan)?;
        validate_trash(&root, plan)?;
        fs::create_dir_all(&plan.trash)
            .map_err(|error| format!("create trash {}: {error}", plan.trash.display()))?;
        let mut result = GcResult::default();
        for deletion in &plan.deletions {
            if !self.movable(&root, plan, deletion) {
                result.failures.push(GcFailure {
                    path: deletion.path.clone(),
                    message: "path is not a contained cache file".into(),
                });
                continue;
            }
            let Some(name) = deletion.path.file_name().and_then(|name| name.to_str()) else {
                result.failures.push(GcFailure {
                    path: deletion.path.clone(),
                    message: "file name is not valid".into(),
                });
                continue;
            };
            let target = plan.trash.join(name);
            match fs::rename(&deletion.path, &target) {
                Ok(()) => {
                    result.files += 1;
                    result.bytes = result.bytes.saturating_add(deletion.bytes);
                }
                Err(error) => result.failures.push(GcFailure {
                    path: deletion.path.clone(),
                    message: error.to_string(),
                }),
            }
        }
        result.note = format!(
            "moved {} file(s) into {} by same-volume rename; restore with rollback, then reclaim space with purge",
            result.files,
            plan.trash.display()
        );
        Ok(result)
    }

    /// Restore every trashed file of a plan to its original path.
    pub fn rollback(&self, plan: &GcPlan) -> Result<GcResult, String> {
        let root = self.validated_root(plan)?;
        validate_trash(&root, plan)?;
        let mut result = GcResult::default();
        for deletion in &plan.deletions {
            if !self.movable(&root, plan, deletion) {
                result.failures.push(GcFailure {
                    path: deletion.path.clone(),
                    message: "path is not a contained cache file".into(),
                });
                continue;
            }
            let Some(name) = deletion.path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let trashed = plan.trash.join(name);
            if !trashed.is_file() {
                continue;
            }
            if deletion.path.exists() {
                result.failures.push(GcFailure {
                    path: deletion.path.clone(),
                    message: "a file already exists at the original path".into(),
                });
                continue;
            }
            match fs::rename(&trashed, &deletion.path) {
                Ok(()) => {
                    result.files += 1;
                    result.bytes = result.bytes.saturating_add(deletion.bytes);
                }
                Err(error) => result.failures.push(GcFailure {
                    path: trashed,
                    message: error.to_string(),
                }),
            }
        }
        let _ = fs::remove_dir(&plan.trash);
        let _ = fs::remove_dir(root.join(TRASH_DIR));
        result.note = format!(
            "restored {} file(s) from {}; any files still in trash were not part of this plan",
            result.files,
            plan.trash.display()
        );
        Ok(result)
    }

    /// Permanently delete the files a plan moved into trash.
    pub fn purge(&self, plan: &GcPlan) -> Result<GcResult, String> {
        let root = self.validated_root(plan)?;
        validate_trash(&root, plan)?;
        let mut result = GcResult::default();
        for deletion in &plan.deletions {
            if !self.movable(&root, plan, deletion) {
                continue;
            }
            let Some(name) = deletion.path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let trashed = plan.trash.join(name);
            if !trashed.is_file() {
                continue;
            }
            match fs::remove_file(&trashed) {
                Ok(()) => {
                    result.files += 1;
                    result.bytes = result.bytes.saturating_add(deletion.bytes);
                }
                Err(error) => result.failures.push(GcFailure {
                    path: trashed,
                    message: error.to_string(),
                }),
            }
        }
        let _ = fs::remove_dir(&plan.trash);
        let _ = fs::remove_dir(root.join(TRASH_DIR));
        result.note = format!(
            "permanently removed {} file(s) from {}; rollback is no longer possible",
            result.files,
            plan.trash.display()
        );
        Ok(result)
    }

    fn validated_root(&self, plan: &GcPlan) -> Result<PathBuf, String> {
        let root = fs::canonicalize(&self.root)
            .map_err(|error| format!("open thumbnail cache {}: {error}", self.root.display()))?;
        if plan.root != root {
            return Err("plan belongs to a different cache root".into());
        }
        Ok(root)
    }

    fn movable(&self, root: &Path, plan: &GcPlan, deletion: &GcDeletion) -> bool {
        let Some(name) = deletion.path.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        contained(root, &deletion.path)
            && safe_name(name)
            && contained(&plan.trash, &plan.trash.join(name))
    }
}

fn empty_report() -> CacheReport {
    CacheReport {
        buckets: AGE_CUTOFFS
            .iter()
            .map(|&younger_than| AgeBucket {
                younger_than: Some(younger_than),
                ..AgeBucket::default()
            })
            .chain(std::iter::once(AgeBucket {
                younger_than: None,
                ..AgeBucket::default()
            }))
            .collect(),
        ..CacheReport::default()
    }
}

fn age_of(modified: SystemTime) -> Duration {
    SystemTime::now()
        .duration_since(modified)
        .unwrap_or_default()
}

fn is_old(entry: &CacheEntry, max_age: Duration) -> bool {
    entry.kind == CacheFileKind::Entry && age_of(entry.modified) > max_age
}

fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.chars().any(|ch| ch == '/' || ch == '\\')
}

/// Allow only a single child component directly under `root`.
fn contained(root: &Path, path: &Path) -> bool {
    path.parent() == Some(root)
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(safe_name)
}

fn is_regular_file(metadata: &fs::Metadata) -> bool {
    #[cfg(not(windows))]
    {
        metadata.is_file()
    }
    #[cfg(windows)]
    {
        if !metadata.is_file() {
            return false;
        }
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    }
}

fn classify(name: &str) -> Option<CacheFileKind> {
    if is_temp_name(name) {
        return Some(CacheFileKind::Temp);
    }
    let (stem, extension) = name.rsplit_once('.')?;
    if CACHE_EXTENSIONS.contains(&extension)
        && stem.len() == 32
        && stem.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        Some(CacheFileKind::Entry)
    } else {
        None
    }
}

fn is_temp_name(name: &str) -> bool {
    // ArtworkCache::atomic_write: <stem>.png.tmp-<pid>-<sequence>
    if let Some(suffix) = name.rsplit_once(".tmp-").map(|(_, suffix)| suffix) {
        let mut parts = suffix.split('-');
        let pid = parts.next().unwrap_or_default();
        let sequence = parts.next().unwrap_or_default();
        if parts.next().is_none()
            && !pid.is_empty()
            && pid.bytes().all(|byte| byte.is_ascii_digit())
            && !sequence.is_empty()
            && sequence.bytes().all(|byte| byte.is_ascii_digit())
        {
            return true;
        }
    }
    // ThumbnailService::reserve_temp: .nova-thumb-<pid>-<sequence>-<stem>.<ext>
    if let Some(rest) = name.strip_prefix(".nova-thumb-") {
        if let Some((head, extension)) = rest.rsplit_once('.') {
            return CACHE_EXTENSIONS.contains(&extension)
                && head.rsplit('-').next().is_some_and(|stem| {
                    stem.len() == 32 && stem.bytes().all(|b| b.is_ascii_hexdigit())
                });
        }
    }
    false
}

fn trash_path(root: &Path) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = NEXT_PLAN.fetch_add(1, Ordering::Relaxed);
    root.join(TRASH_DIR)
        .join(format!("{}-{nanos}-{sequence}", std::process::id()))
}

fn validate_trash(root: &Path, plan: &GcPlan) -> Result<(), String> {
    let parent = root.join(TRASH_DIR);
    if plan.trash.parent() != Some(parent.as_path())
        || !plan
            .trash
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(safe_name)
    {
        return Err("plan has an invalid trash directory".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thumbnail_service::ThumbnailOptions;
    use std::fs::OpenOptions;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "nova-gc-test-{label}-{}-{id}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn put(root: &Path, name: &str, bytes: usize, modified: SystemTime) -> PathBuf {
        let path = root.join(name);
        fs::write(&path, vec![b'x'; bytes]).unwrap();
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        path
    }

    fn ago(duration: Duration) -> SystemTime {
        SystemTime::now()
            .checked_sub(duration)
            .expect("test time is representable")
    }

    fn stem(number: u32) -> String {
        format!("{number:032x}")
    }

    fn entry(number: u32, extension: &str) -> String {
        format!("{}.{}", stem(number), extension)
    }

    fn bucket(report: &CacheReport, cutoff: Duration) -> &AgeBucket {
        report
            .buckets
            .iter()
            .find(|bucket| bucket.younger_than == Some(cutoff))
            .unwrap()
    }

    #[test]
    fn reports_totals_and_counts_by_age() {
        let temp = TempDir::new("report");
        let gc = ThumbnailGc::new(&temp.0);
        put(
            &temp.0,
            &entry(1, "png"),
            10,
            ago(Duration::from_secs(2 * 86400)),
        );
        put(
            &temp.0,
            &entry(2, "jpg"),
            20,
            ago(Duration::from_secs(8 * 86400)),
        );
        put(
            &temp.0,
            &format!(".nova-thumb-100-0-{}.webp", stem(3)),
            5,
            ago(Duration::from_secs(3600)),
        );
        let scan = gc.scan().unwrap();
        assert_eq!(scan.root(), fs::canonicalize(&temp.0).unwrap().as_path());
        let report = scan.report();
        assert_eq!((report.total_files, report.total_bytes), (3, 35));
        assert_eq!((report.temp_files, report.temp_bytes), (1, 5));
        let day = bucket(report, Duration::from_secs(86400));
        assert_eq!((day.files, day.bytes), (1, 5));
        let week = bucket(report, Duration::from_secs(7 * 86400));
        assert_eq!((week.files, week.bytes), (1, 10));
        let month = bucket(report, Duration::from_secs(30 * 86400));
        assert_eq!((month.files, month.bytes), (1, 20));
    }

    #[test]
    fn size_eviction_deletes_oldest_first_and_plan_is_a_dry_run() {
        let temp = TempDir::new("size");
        let policy = GcPolicy {
            max_bytes: 200,
            ..GcPolicy::default()
        };
        let gc = ThumbnailGc::new(&temp.0).with_policy(policy);
        let paths: Vec<_> = (1..=4)
            .map(|index| {
                put(
                    &temp.0,
                    &entry(index, "png"),
                    100,
                    ago(Duration::from_secs(u64::from(index) * 3600)),
                )
            })
            .collect();
        let plan = gc.plan().unwrap();
        let deletions = plan.deletions();
        assert_eq!(deletions.len(), 2);
        assert!(deletions
            .iter()
            .all(|item| item.reason == GcReason::OverBudget));
        assert_eq!(deletions[0].path.file_name(), paths[3].file_name());
        assert_eq!(deletions[1].path.file_name(), paths[2].file_name());
        assert_eq!(plan.bytes(), 200);

        // Planning changed nothing on disk.
        assert_eq!(gc.scan().unwrap().entries().len(), 4);
        let result = gc.execute(&plan).unwrap();
        assert!(result.failures.is_empty());
        assert_eq!((result.files, result.bytes), (2, 200));
        assert!(result.note.contains("rollback"));
        assert!(!paths[3].exists() && !paths[2].exists());
        assert!(paths[0].exists() && paths[1].exists());
        for item in deletions {
            assert!(plan.trash().join(item.path.file_name().unwrap()).is_file());
        }
    }

    #[test]
    fn age_eviction_selects_only_stale_entries() {
        let temp = TempDir::new("age");
        let policy = GcPolicy {
            max_age: Duration::from_secs(86400),
            ..GcPolicy::default()
        };
        let gc = ThumbnailGc::new(&temp.0).with_policy(policy);
        let stale = put(
            &temp.0,
            &entry(1, "png"),
            10,
            ago(Duration::from_secs(2 * 86400)),
        );
        let fresh = put(
            &temp.0,
            &entry(2, "png"),
            10,
            ago(Duration::from_secs(3600)),
        );
        let plan = gc.plan().unwrap();
        assert_eq!(plan.deletions().len(), 1);
        assert_eq!(plan.deletions()[0].path.file_name(), stale.file_name());
        assert_eq!(plan.deletions()[0].reason, GcReason::TooOld);
        assert!(fresh.is_file());
    }

    #[test]
    fn protected_artwork_thumbnail_and_video_keys_survive() {
        let temp = TempDir::new("protected");
        let artwork = ArtworkKey::provider("tmdb", "42", "poster");
        let thumbnail = ThumbnailKey::new(
            Path::new("movie.mp4"),
            UNIX_EPOCH,
            1.0,
            &ThumbnailOptions::default(),
        );
        let artwork_path = put(
            &temp.0,
            &format!("{}.png", artwork.file_stem()),
            10,
            ago(Duration::from_secs(10 * 86400)),
        );
        let thumbnail_path = put(
            &temp.0,
            &format!("{}.jpg", thumbnail.as_str()),
            10,
            ago(Duration::from_secs(10 * 86400)),
        );
        let extra = put(
            &temp.0,
            &entry(9, "webp"),
            10,
            ago(Duration::from_secs(10 * 86400)),
        );
        let mut policy = GcPolicy {
            max_age: Duration::from_secs(86400),
            ..GcPolicy::default()
        };
        policy.protect_artwork_key(&artwork);
        policy.protect_thumbnail_key(&thumbnail, ThumbnailFormat::Jpeg);
        policy.protect_path(&extra);
        let gc = ThumbnailGc::new(&temp.0).with_policy(policy);
        assert!(gc.plan().unwrap().is_empty());

        let mut policy = gc.policy().clone();
        policy.protected.clear();
        let gc = ThumbnailGc::new(&temp.0).with_policy(policy);
        assert_eq!(gc.plan().unwrap().deletions().len(), 3);
        assert!(artwork_path.is_file() && thumbnail_path.is_file() && extra.is_file());
    }

    #[test]
    fn orphaned_temp_files_are_collected() {
        let temp = TempDir::new("temps");
        let gc = ThumbnailGc::new(&temp.0);
        let video_temp = put(
            &temp.0,
            &format!(".nova-thumb-100-7-{}.png", stem(1)),
            10,
            SystemTime::now(),
        );
        let artwork_temp = put(
            &temp.0,
            &format!("{}.jpg.tmp-100-8", stem(2)),
            10,
            SystemTime::now(),
        );
        let malformed = put(&temp.0, ".nova-thumb-bad.png", 10, SystemTime::now());
        let plan = gc.plan().unwrap();
        assert_eq!(plan.deletions().len(), 2);
        assert!(plan
            .deletions()
            .iter()
            .all(|item| item.reason == GcReason::OrphanedTemp));
        gc.execute(&plan).unwrap();
        assert!(!video_temp.exists() && !artwork_temp.exists());
        assert!(malformed.is_file());
    }

    #[test]
    fn unknown_files_directories_and_subdirectories_are_ignored() {
        let temp = TempDir::new("unknown");
        let gc = ThumbnailGc::new(&temp.0);
        let note = put(
            &temp.0,
            "notes.txt",
            10,
            ago(Duration::from_secs(10 * 86400)),
        );
        let hidden = put(&temp.0, ".hidden", 10, ago(Duration::from_secs(10 * 86400)));
        fs::create_dir(temp.0.join(entry(3, "png"))).unwrap();
        fs::create_dir(temp.0.join("sub")).unwrap();
        put(
            &temp.0.join("sub"),
            &entry(4, "png"),
            10,
            ago(Duration::from_secs(10 * 86400)),
        );
        assert!(gc.plan().unwrap().is_empty());
        assert!(note.is_file() && hidden.is_file());
        assert!(temp.0.join("sub").join(entry(4, "png")).is_file());
    }

    #[test]
    fn batch_limit_bounds_the_plan() {
        let temp = TempDir::new("batch");
        let policy = GcPolicy {
            max_age: Duration::from_secs(86400),
            batch_limit: 3,
            ..GcPolicy::default()
        };
        let gc = ThumbnailGc::new(&temp.0).with_policy(policy);
        for index in 1..=10 {
            put(
                &temp.0,
                &entry(index, "png"),
                10,
                ago(Duration::from_secs((index + 10) as u64 * 86400)),
            );
        }
        let plan = gc.plan().unwrap();
        assert_eq!(plan.deletions().len(), 3);
        assert_eq!(
            plan.deletions()[0].path.file_name(),
            temp.0.join(entry(10, "png")).file_name()
        );
    }

    #[test]
    fn rollback_restores_and_purge_reclaims_permanently() {
        let temp = TempDir::new("lifecycle");
        let policy = GcPolicy {
            max_age: Duration::from_secs(86400),
            ..GcPolicy::default()
        };
        let gc = ThumbnailGc::new(&temp.0).with_policy(policy);
        let first = put(
            &temp.0,
            &entry(1, "png"),
            10,
            ago(Duration::from_secs(10 * 86400)),
        );
        let second = put(
            &temp.0,
            &entry(2, "jpg"),
            20,
            ago(Duration::from_secs(9 * 86400)),
        );
        let plan = gc.plan().unwrap();
        gc.execute(&plan).unwrap();
        assert!(!first.exists() && !second.exists());
        assert!(plan.trash().is_dir());

        let restored = gc.rollback(&plan).unwrap();
        assert_eq!((restored.files, restored.bytes), (2, 30));
        assert!(first.is_file() && second.is_file());
        assert!(!plan.trash().exists());

        let plan = gc.plan().unwrap();
        gc.execute(&plan).unwrap();
        let purged = gc.purge(&plan).unwrap();
        assert_eq!((purged.files, purged.bytes), (2, 30));
        assert!(purged.note.contains("no longer possible"));
        assert!(!plan.trash().exists());
        assert!(!first.exists() && !second.exists());
    }

    #[test]
    fn foreign_plans_and_outside_paths_are_rejected() {
        let first = TempDir::new("root-a");
        let second = TempDir::new("root-b");
        let policy = GcPolicy {
            max_age: Duration::from_secs(86400),
            ..GcPolicy::default()
        };
        let gc = ThumbnailGc::new(&first.0).with_policy(policy);
        let outside = put(
            &second.0,
            &entry(1, "png"),
            10,
            ago(Duration::from_secs(10 * 86400)),
        );
        let inside = put(
            &first.0,
            &entry(2, "png"),
            10,
            ago(Duration::from_secs(10 * 86400)),
        );
        let mut plan = gc.plan().unwrap();
        assert_eq!(plan.deletions()[0].path.file_name(), inside.file_name());
        let other_gc = ThumbnailGc::new(&second.0);
        assert!(other_gc.execute(&plan).is_err());

        plan.deletions_mut()[0].path = outside.clone();
        let result = gc.execute(&plan).unwrap();
        assert_eq!(result.files, 0);
        assert_eq!(result.failures.len(), 1);
        assert!(outside.is_file() && inside.is_file());
    }

    #[test]
    fn missing_root_scans_as_empty() {
        let temp = TempDir::new("missing");
        let gc = ThumbnailGc::new(temp.0.join("absent"));
        let scan = gc.scan().unwrap();
        assert!(scan.entries().is_empty());
        assert_eq!(scan.report().total_files, 0);
        assert_eq!(scan.report().buckets.len(), 5);
    }
}

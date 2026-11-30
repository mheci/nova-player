//! UI-free executor for [`crate::media_rename::MovePlan`].
//!
//! `media_rename` only renders a dry-run plan; this module is the slice that
//! touches the filesystem. It re-checks every source and target against a
//! [`FileSystem`] before writing anything, orders media ahead of sidecars,
//! keeps a journal of completed mutations, and replays it in reverse on
//! failure. All I/O goes through the trait so a fake can drive tests; no GPUI,
//! network or direct `std::fs` call lives in the execution path.
//!
//! Reference rewrites (library paths and NFO artwork paths) go through a
//! caller-supplied [`ReferenceUpdater`]; the executor never parses or writes
//! NFO itself. Each rewrite is journaled with an inverted update so a rollback
//! asks the same updater to restore it, in reverse order.

use std::collections::HashSet;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::media_rename::{identity_key, under_root, MoveKind, MovePlan, ReferenceUpdate};

/// Read facts needed by preflight plus the four mutating primitives. `delete`
/// removes a file or an empty directory; rollback only ever deletes emptied
/// directories and copies restored by the executor.
pub trait FileSystem {
    fn exists(&self, path: &Path) -> std::result::Result<bool, String>;
    fn info(&self, path: &Path) -> std::result::Result<FileInfo, String>;
    fn create_dir(&self, path: &Path) -> std::result::Result<(), String>;
    /// Move `from` to a path that must not already exist.
    fn rename(&self, from: &Path, to: &Path) -> std::result::Result<(), String>;
    /// Copy a file to a path that must not already exist; return bytes written.
    fn copy(&self, from: &Path, to: &Path) -> std::result::Result<u64, String>;
    fn delete(&self, path: &Path) -> std::result::Result<(), String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    pub len: u64,
    /// Identity of the volume holding the path. Equal values mean `rename`
    /// can stay on one filesystem.
    pub volume: String,
}

/// Production adapter. `volume` is derived from the path's root prefix.
pub struct RealFileSystem;

impl FileSystem for RealFileSystem {
    fn exists(&self, path: &Path) -> std::result::Result<bool, String> {
        Ok(path.exists())
    }

    fn info(&self, path: &Path) -> std::result::Result<FileInfo, String> {
        let metadata =
            std::fs::metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
        Ok(FileInfo {
            len: metadata.len(),
            volume: volume_of(path),
        })
    }

    fn create_dir(&self, path: &Path) -> std::result::Result<(), String> {
        std::fs::create_dir_all(path).map_err(|e| format!("create dir {}: {e}", path.display()))
    }

    fn rename(&self, from: &Path, to: &Path) -> std::result::Result<(), String> {
        std::fs::rename(from, to)
            .map_err(|e| format!("rename {} -> {}: {e}", from.display(), to.display()))
    }

    fn copy(&self, from: &Path, to: &Path) -> std::result::Result<u64, String> {
        std::fs::copy(from, to)
            .map_err(|e| format!("copy {} -> {}: {e}", from.display(), to.display()))
    }

    fn delete(&self, path: &Path) -> std::result::Result<(), String> {
        let metadata = std::fs::symlink_metadata(path)
            .map_err(|e| format!("stat {} for delete: {e}", path.display()))?;
        let result = if metadata.is_dir() {
            std::fs::remove_dir(path)
        } else {
            std::fs::remove_file(path)
        };
        result.map_err(|e| format!("delete {}: {e}", path.display()))
    }
}

// shortcut: volume identity uses the path's root prefix (drive letter or UNC
// share); a junction or mount point on the same drive is treated as one volume,
// so such a move falls back only if the rename itself fails with source intact.
fn volume_of(path: &Path) -> String {
    match path.components().next() {
        Some(Component::Prefix(prefix)) => prefix.as_os_str().to_string_lossy().into_owned(),
        _ => String::new(),
    }
}

/// Applies a [`ReferenceUpdate`] to external state (library index, NFO file).
/// Rollback calls the same updater with the fields swapped.
pub trait ReferenceUpdater {
    fn update(&self, reference: &ReferenceUpdate) -> std::result::Result<(), String>;
}

impl<F> ReferenceUpdater for F
where
    F: Fn(&ReferenceUpdate) -> std::result::Result<(), String>,
{
    fn update(&self, reference: &ReferenceUpdate) -> std::result::Result<(), String> {
        self(reference)
    }
}

impl ReferenceUpdater for () {
    fn update(&self, _reference: &ReferenceUpdate) -> std::result::Result<(), String> {
        Ok(())
    }
}

pub type Result<T> = std::result::Result<T, ExecuteError>;

/// What the executor observed at the point it stopped. On failure the report
/// is attached to [`ExecuteError::RolledBack`] so callers can see how far the
/// plan got and what restore steps failed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecuteReport {
    pub dry_run: bool,
    pub moves: usize,
    pub directories: usize,
    pub copies: usize,
    pub references: usize,
    pub rolled_back: bool,
    pub rollback_failures: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecuteError {
    /// The plan is not executable (e.g. still flagged as a dry run, or a no-op).
    InvalidPlan(String),
    /// A source, target or reference path escapes the library root.
    OutsideRoot(PathBuf),
    SourceMissing(PathBuf),
    /// A target already exists and is not the same file under a different case.
    TargetExists(PathBuf),
    DuplicateTarget(PathBuf),
    Io {
        operation: &'static str,
        path: PathBuf,
        cause: String,
    },
    SizeMismatch {
        path: PathBuf,
        expected: u64,
        actual: u64,
    },
    Reference(String),
    RolledBack {
        cause: Box<ExecuteError>,
        failures: Vec<String>,
        partial: ExecuteReport,
    },
}

impl fmt::Display for ExecuteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPlan(message) => write!(f, "invalid move plan: {message}"),
            Self::OutsideRoot(path) => write!(f, "path is outside the library root: {}", path.display()),
            Self::SourceMissing(path) => write!(f, "planned source is missing: {}", path.display()),
            Self::TargetExists(path) => write!(f, "target already exists: {}", path.display()),
            Self::DuplicateTarget(path) => write!(f, "duplicate target: {}", path.display()),
            Self::Io {
                operation,
                path,
                cause,
            } => write!(f, "{operation} failed on {}: {cause}", path.display()),
            Self::SizeMismatch {
                path,
                expected,
                actual,
            } => write!(
                f,
                "copy of {} reported {actual} bytes, expected {expected}",
                path.display()
            ),
            Self::Reference(message) => write!(f, "reference update failed: {message}"),
            Self::RolledBack {
                cause,
                failures,
                partial,
            } => write!(
                f,
                "rename rolled back after {cause} ({} restore failures, {} moves had applied); state: {partial:?}",
                failures.len(),
                partial.moves,
            ),
        }
    }
}

impl std::error::Error for ExecuteError {}

fn io_error(operation: &'static str, path: &Path, cause: String) -> ExecuteError {
    ExecuteError::Io {
        operation,
        path: path.to_path_buf(),
        cause,
    }
}

fn invert(update: &ReferenceUpdate) -> ReferenceUpdate {
    ReferenceUpdate {
        kind: update.kind,
        holder: update.holder.clone(),
        from: update.to.clone(),
        to: update.from.clone(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Strategy {
    Rename,
    /// Windows path identity folds case and trailing dots/spaces. A direct
    /// rename can be a no-op, so stage in the same directory first.
    CaseOnly,
    CrossVolume,
}

#[derive(Debug, Clone)]
struct Step {
    from: PathBuf,
    to: PathBuf,
    kind: MoveKind,
    strategy: Strategy,
    staging: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
struct Prepared {
    steps: Vec<Step>,
}

#[derive(Debug)]
enum JournalEntry {
    CreatedDir {
        path: PathBuf,
    },
    Renamed {
        from: PathBuf,
        to: PathBuf,
    },
    Copied {
        to: PathBuf,
    },
    SourceDeleted {
        from: PathBuf,
        to: PathBuf,
        bytes: u64,
    },
    Reference {
        update: ReferenceUpdate,
    },
}

#[derive(Debug, Clone, Copy, Default)]
struct Counters {
    moves: usize,
    directories: usize,
    copies: usize,
    references: usize,
}

impl Counters {
    fn report(self, dry_run: bool) -> ExecuteReport {
        ExecuteReport {
            dry_run,
            moves: self.moves,
            directories: self.directories,
            copies: self.copies,
            references: self.references,
            rolled_back: false,
            rollback_failures: Vec::new(),
        }
    }
}

/// Validate and apply a [`MovePlan`] under `root`. A plan still carrying
/// `dry_run = true` is refused by [`Self::execute`]; callers must opt in by
/// clearing that flag, or use [`Self::dry_run`] to inspect without writes.
pub struct RenameExecutor<'a, F: FileSystem, R: ReferenceUpdater> {
    plan: &'a MovePlan,
    root: &'a Path,
    fs: &'a F,
    updater: &'a R,
}

impl<'a, F: FileSystem, R: ReferenceUpdater> RenameExecutor<'a, F, R> {
    pub fn new(plan: &'a MovePlan, root: &'a Path, fs: &'a F, updater: &'a R) -> Self {
        Self {
            plan,
            root,
            fs,
            updater,
        }
    }

    /// Re-check every source, target and reference. No mutation is performed.
    pub fn validate(&self) -> Result<()> {
        self.prepare().map(|_| ())
    }

    /// Validate and describe the work without writing anything.
    pub fn dry_run(&self) -> Result<ExecuteReport> {
        let prepared = self.prepare()?;
        let mut counters = Counters {
            moves: prepared.steps.len(),
            copies: prepared
                .steps
                .iter()
                .filter(|step| step.strategy == Strategy::CrossVolume)
                .count(),
            references: self.plan.references.len(),
            ..Counters::default()
        };
        let mut parents = HashSet::new();
        for step in &prepared.steps {
            if let Some(parent) = step.to.parent().filter(|path| !path.as_os_str().is_empty()) {
                if parents.insert(identity_key(parent)) && !self.exists(parent)? {
                    counters.directories += 1;
                }
            }
        }
        Ok(counters.report(true))
    }

    /// Validate and apply. A failed write or reference update replays the
    /// journal in reverse and returns the partial state with restore failures.
    pub fn execute(&self) -> Result<ExecuteReport> {
        if self.plan.dry_run {
            return Err(ExecuteError::InvalidPlan(
                "plan is marked dry-run; clear the flag before executing".into(),
            ));
        }
        let prepared = self.prepare()?;
        let mut journal = Vec::new();
        let mut counters = Counters::default();
        if let Err(cause) = self.apply(&prepared, &mut journal, &mut counters) {
            let failures = rollback(&journal, self.fs, self.updater);
            let mut partial = counters.report(false);
            partial.rolled_back = true;
            partial.rollback_failures = failures.clone();
            return Err(ExecuteError::RolledBack {
                cause: Box::new(cause),
                failures,
                partial,
            });
        }
        Ok(counters.report(false))
    }

    fn prepare(&self) -> Result<Prepared> {
        if !under_root(self.root, self.root) {
            return Err(ExecuteError::OutsideRoot(self.root.to_path_buf()));
        }
        let mut steps: Vec<Step> = self
            .plan
            .moves
            .iter()
            .map(|move_| Step {
                from: move_.from.clone(),
                to: move_.to.clone(),
                kind: move_.kind,
                strategy: Strategy::Rename,
                staging: None,
            })
            .collect();
        // Stable sort: media precedes every sidecar, NFO precedes artwork that
        // an NFO reference may point at.
        steps.sort_by_key(|step| step.kind);

        let mut targets = HashSet::new();
        for step in &mut steps {
            self.check_path(&step.from)?;
            self.check_path(&step.to)?;
            if step.from.file_name().is_none() || step.to.file_name().is_none() {
                return Err(ExecuteError::InvalidPlan("move without a file name".into()));
            }
            if !targets.insert(identity_key(&step.to)) {
                return Err(ExecuteError::DuplicateTarget(step.to.clone()));
            }
            if !self.exists(&step.from)? {
                return Err(ExecuteError::SourceMissing(step.from.clone()));
            }
            if identity_key(&step.from) == identity_key(&step.to) {
                if step.from == step.to {
                    return Err(ExecuteError::InvalidPlan("no-op move".into()));
                }
                step.strategy = Strategy::CaseOnly;
                step.staging = Some(self.staging_path(&step.to)?);
            } else {
                if self.exists(&step.to)? {
                    return Err(ExecuteError::TargetExists(step.to.clone()));
                }
                let from_volume = self.volume_for(&step.from)?;
                let to_volume = self.volume_for(step.to.parent().unwrap_or(self.root))?;
                step.strategy = if from_volume == to_volume {
                    Strategy::Rename
                } else {
                    Strategy::CrossVolume
                };
            }
        }

        for update in &self.plan.references {
            self.check_path(&update.from)?;
            self.check_path(&update.to)?;
            if let Some(holder) = &update.holder {
                self.check_path(holder)?;
            }
        }
        Ok(Prepared { steps })
    }

    fn check_path(&self, path: &Path) -> Result<()> {
        if !under_root(self.root, path) {
            return Err(ExecuteError::OutsideRoot(path.to_path_buf()));
        }
        Ok(())
    }

    fn apply(
        &self,
        prepared: &Prepared,
        journal: &mut Vec<JournalEntry>,
        counters: &mut Counters,
    ) -> Result<()> {
        for step in &prepared.steps {
            self.perform(step, journal, counters)?;
        }
        for update in &self.plan.references {
            self.updater
                .update(update)
                .map_err(ExecuteError::Reference)?;
            journal.push(JournalEntry::Reference {
                update: invert(update),
            });
            counters.references += 1;
        }
        Ok(())
    }

    fn perform(
        &self,
        step: &Step,
        journal: &mut Vec<JournalEntry>,
        counters: &mut Counters,
    ) -> Result<()> {
        if let Some(parent) = step.to.parent().filter(|path| !path.as_os_str().is_empty()) {
            if !self.exists(parent)? {
                self.fs
                    .create_dir(parent)
                    .map_err(|cause| io_error("create_dir", parent, cause))?;
                journal.push(JournalEntry::CreatedDir {
                    path: parent.to_path_buf(),
                });
                counters.directories += 1;
            }
        }
        match step.strategy {
            Strategy::CaseOnly => {
                let staging = step.staging.as_ref().expect("case-only staging path");
                self.rename(&step.from, staging)?;
                journal.push(JournalEntry::Renamed {
                    from: step.from.clone(),
                    to: staging.clone(),
                });
                self.rename(staging, &step.to)?;
                journal.push(JournalEntry::Renamed {
                    from: staging.clone(),
                    to: step.to.clone(),
                });
                counters.moves += 1;
            }
            Strategy::CrossVolume => self.copy_delete(step, journal, counters)?,
            Strategy::Rename => match self.fs.rename(&step.from, &step.to) {
                Ok(()) => {
                    journal.push(JournalEntry::Renamed {
                        from: step.from.clone(),
                        to: step.to.clone(),
                    });
                    counters.moves += 1;
                }
                Err(cause) => {
                    // Mount points and junctions can cross volumes despite a
                    // matching prefix; only fall back when nothing was moved.
                    if !self.exists(&step.from)? || self.exists(&step.to)? {
                        return Err(io_error("rename", &step.from, cause));
                    }
                    self.copy_delete(step, journal, counters)?;
                }
            },
        }
        Ok(())
    }

    fn copy_delete(
        &self,
        step: &Step,
        journal: &mut Vec<JournalEntry>,
        counters: &mut Counters,
    ) -> Result<()> {
        let copied = self
            .fs
            .copy(&step.from, &step.to)
            .map_err(|cause| io_error("copy", &step.from, cause))?;
        journal.push(JournalEntry::Copied {
            to: step.to.clone(),
        });
        let expected = self.info(&step.from)?.len;
        if copied != expected {
            return Err(ExecuteError::SizeMismatch {
                path: step.from.clone(),
                expected,
                actual: copied,
            });
        }
        self.delete(&step.from)?;
        journal.push(JournalEntry::SourceDeleted {
            from: step.from.clone(),
            to: step.to.clone(),
            bytes: copied,
        });
        counters.moves += 1;
        counters.copies += 1;
        Ok(())
    }

    fn exists(&self, path: &Path) -> Result<bool> {
        self.fs
            .exists(path)
            .map_err(|cause| io_error("exists", path, cause))
    }

    fn info(&self, path: &Path) -> Result<FileInfo> {
        self.fs
            .info(path)
            .map_err(|cause| io_error("stat", path, cause))
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        self.fs
            .rename(from, to)
            .map_err(|cause| io_error("rename", from, cause))
    }

    fn delete(&self, path: &Path) -> Result<()> {
        self.fs
            .delete(path)
            .map_err(|cause| io_error("delete", path, cause))
    }

    /// Nearest existing path's volume. Targets may live in a directory that
    /// does not exist yet, so walk up to the root instead of statting `to`.
    fn volume_for(&self, path: &Path) -> Result<String> {
        let mut cursor = Some(path);
        while let Some(candidate) = cursor {
            if self.exists(candidate)? {
                return Ok(self.info(candidate)?.volume);
            }
            cursor = candidate.parent();
        }
        Ok(String::new())
    }

    fn staging_path(&self, to: &Path) -> Result<PathBuf> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let parent = to.parent().unwrap_or_else(|| Path::new(""));
        let name = to.file_name().unwrap_or_default().to_string_lossy();
        let mut index = SEQ.fetch_add(1, Ordering::Relaxed);
        loop {
            let candidate = parent.join(format!(
                ".nova-rename-{}-{index}-{name}",
                std::process::id()
            ));
            if !self.exists(&candidate)? {
                return Ok(candidate);
            }
            index = index.wrapping_add(1);
        }
    }
}

/// Best-effort replay: every entry is attempted even if an earlier restore
/// failed, and the errors are returned to the caller.
fn rollback<F: FileSystem, R: ReferenceUpdater>(
    journal: &[JournalEntry],
    fs: &F,
    updater: &R,
) -> Vec<String> {
    let mut failures = Vec::new();
    for entry in journal.iter().rev() {
        let result = match entry {
            JournalEntry::CreatedDir { path } => fs.delete(path),
            JournalEntry::Renamed { from, to } => fs.rename(to, from),
            JournalEntry::Copied { to } => fs.delete(to),
            JournalEntry::SourceDeleted { from, to, bytes } => match fs.copy(to, from) {
                Ok(written) if written == *bytes => Ok(()),
                Ok(written) => Err(format!("restore copied {written} bytes, expected {bytes}")),
                Err(error) => Err(error),
            },
            JournalEntry::Reference { update } => updater.update(update),
        };
        if let Err(error) = result {
            failures.push(format!("{entry:?}: {error}"));
        }
    }
    failures
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_rename::{FileMove, ReferenceKind};
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    #[derive(Clone)]
    struct Entry {
        path: PathBuf,
        bytes: Vec<u8>,
        volume: String,
        is_dir: bool,
    }

    #[derive(Default)]
    struct FakeState {
        entries: BTreeMap<String, Entry>,
        volumes: BTreeMap<String, String>,
        default_volume: String,
        log: Vec<String>,
        fail_at: Vec<usize>,
        fail_renames: bool,
        reported_copy_len: Option<u64>,
        ticks: usize,
    }

    struct FakeFs(RefCell<FakeState>);

    impl FakeFs {
        fn new(default_volume: &str) -> Self {
            let mut state = FakeState::default();
            state.default_volume = default_volume.into();
            Self(RefCell::new(state))
        }

        fn insert_file(&self, path: &Path, bytes: Vec<u8>) {
            self.0.borrow_mut().entries.insert(
                identity_key(path),
                Entry {
                    path: path.to_path_buf(),
                    bytes,
                    volume: String::new(),
                    is_dir: false,
                },
            );
        }

        fn insert_dir(&self, path: &Path, volume: Option<&str>) {
            let mut state = self.0.borrow_mut();
            state.entries.insert(
                identity_key(path),
                Entry {
                    path: path.to_path_buf(),
                    bytes: Vec::new(),
                    volume: String::new(),
                    is_dir: true,
                },
            );
            if let Some(volume) = volume {
                state.volumes.insert(identity_key(path), volume.into());
            }
        }

        fn bytes_at(&self, path: &Path) -> Option<Vec<u8>> {
            self.0
                .borrow()
                .entries
                .get(&identity_key(path))
                .filter(|entry| !entry.is_dir)
                .map(|entry| entry.bytes.clone())
        }

        fn path_of(&self, path: &Path) -> Option<PathBuf> {
            self.0
                .borrow()
                .entries
                .get(&identity_key(path))
                .map(|entry| entry.path.clone())
        }

        fn exists_entry(&self, path: &Path) -> bool {
            self.0.borrow().entries.contains_key(&identity_key(path))
        }

        fn log(&self) -> Vec<String> {
            self.0.borrow().log.clone()
        }

        fn fail_at(&self, index: usize) {
            let mut state = self.0.borrow_mut();
            state.fail_at = vec![index];
            state.ticks = 0;
        }

        fn fail_at_ticks(&self, indices: &[usize]) {
            let mut state = self.0.borrow_mut();
            state.fail_at = indices.to_vec();
            state.ticks = 0;
        }

        fn fail_renames(&self) {
            self.0.borrow_mut().fail_renames = true;
        }

        fn report_copy_len(&self, len: u64) {
            self.0.borrow_mut().reported_copy_len = Some(len);
        }

        fn volume(&self, entry: &Entry) -> String {
            let state = self.0.borrow();
            let mut cursor = Some(entry.path.as_path());
            while let Some(path) = cursor {
                if let Some(volume) = state.volumes.get(&identity_key(path)) {
                    return volume.clone();
                }
                cursor = path.parent();
            }
            state.default_volume.clone()
        }

        fn tick(&self) -> std::result::Result<(), String> {
            let mut state = self.0.borrow_mut();
            let index = state.ticks;
            state.ticks += 1;
            if state.fail_at.contains(&index) {
                return Err("injected failure".into());
            }
            Ok(())
        }
    }

    impl FileSystem for FakeFs {
        fn exists(&self, path: &Path) -> std::result::Result<bool, String> {
            Ok(self.exists_entry(path))
        }

        fn info(&self, path: &Path) -> std::result::Result<FileInfo, String> {
            let state = self.0.borrow();
            let entry = state
                .entries
                .get(&identity_key(path))
                .ok_or_else(|| format!("not found: {}", path.display()))?;
            Ok(FileInfo {
                len: if entry.is_dir {
                    0
                } else {
                    entry.bytes.len() as u64
                },
                volume: self.volume(entry),
            })
        }

        fn create_dir(&self, path: &Path) -> std::result::Result<(), String> {
            self.tick()?;
            self.0
                .borrow_mut()
                .log
                .push(format!("mkdir:{}", path.display()));
            self.insert_dir(path, None);
            Ok(())
        }

        fn rename(&self, from: &Path, to: &Path) -> std::result::Result<(), String> {
            self.tick()?;
            self.0
                .borrow_mut()
                .log
                .push(format!("rename:{}->{}", from.display(), to.display()));
            if self.0.borrow().fail_renames {
                return Err("injected rename failure".into());
            }
            let mut state = self.0.borrow_mut();
            let from_key = identity_key(from);
            let to_key = identity_key(to);
            if !state.entries.contains_key(&from_key) {
                return Err(format!("source missing: {}", from.display()));
            }
            if state.entries.contains_key(&to_key) {
                return Err(format!("target exists: {}", to.display()));
            }
            let mut entry = state.entries.remove(&from_key).unwrap();
            entry.path = to.to_path_buf();
            state.entries.insert(to_key, entry);
            Ok(())
        }

        fn copy(&self, from: &Path, to: &Path) -> std::result::Result<u64, String> {
            self.tick()?;
            self.0
                .borrow_mut()
                .log
                .push(format!("copy:{}->{}", from.display(), to.display()));
            let mut state = self.0.borrow_mut();
            let from_key = identity_key(from);
            let to_key = identity_key(to);
            let Some(entry) = state.entries.get(&from_key) else {
                return Err(format!("source missing: {}", from.display()));
            };
            if state.entries.contains_key(&to_key) {
                return Err(format!("target exists: {}", to.display()));
            }
            let bytes = entry.bytes.clone();
            let len = bytes.len() as u64;
            state.entries.insert(
                to_key,
                Entry {
                    path: to.to_path_buf(),
                    bytes,
                    volume: String::new(),
                    is_dir: false,
                },
            );
            Ok(state.reported_copy_len.unwrap_or(len))
        }

        fn delete(&self, path: &Path) -> std::result::Result<(), String> {
            self.tick()?;
            self.0
                .borrow_mut()
                .log
                .push(format!("delete:{}", path.display()));
            let mut state = self.0.borrow_mut();
            let key = identity_key(path);
            let entry = state
                .entries
                .get(&key)
                .ok_or_else(|| format!("not found: {}", path.display()))?;
            if entry.is_dir
                && state
                    .entries
                    .values()
                    .any(|other| other.path.parent() == Some(path))
            {
                return Err(format!("directory not empty: {}", path.display()));
            }
            state.entries.remove(&key);
            Ok(())
        }
    }

    fn root() -> PathBuf {
        PathBuf::from(r"C:\lib")
    }

    fn move_file(from: &Path, to: &Path, kind: MoveKind) -> FileMove {
        FileMove {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
            kind,
        }
    }

    fn library_ref(from: &Path, to: &Path) -> ReferenceUpdate {
        ReferenceUpdate {
            kind: ReferenceKind::LibraryPath,
            holder: None,
            from: from.to_path_buf(),
            to: to.to_path_buf(),
        }
    }

    fn artwork_ref(holder: &Path, from: &Path, to: &Path) -> ReferenceUpdate {
        ReferenceUpdate {
            kind: ReferenceKind::NfoArtwork,
            holder: Some(holder.to_path_buf()),
            from: from.to_path_buf(),
            to: to.to_path_buf(),
        }
    }

    fn plan(moves: Vec<FileMove>, references: Vec<ReferenceUpdate>) -> MovePlan {
        MovePlan {
            moves,
            references,
            dry_run: false,
        }
    }

    #[derive(Default)]
    struct Recorder {
        calls: RefCell<Vec<ReferenceUpdate>>,
        fail_at: Option<usize>,
    }

    impl Recorder {
        fn failing_on(index: usize) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                fail_at: Some(index),
            }
        }

        fn calls(&self) -> Vec<ReferenceUpdate> {
            self.calls.borrow().clone()
        }
    }

    impl ReferenceUpdater for Recorder {
        fn update(&self, reference: &ReferenceUpdate) -> std::result::Result<(), String> {
            let index = self.calls.borrow().len();
            self.calls.borrow_mut().push(reference.clone());
            if self.fail_at == Some(index) {
                return Err("injected reference failure".into());
            }
            Ok(())
        }
    }

    #[test]
    fn happy_path_moves_media_and_updates_library_reference() {
        let fs = FakeFs::new("C:");
        fs.insert_dir(&root(), None);
        let from = root().join("arrival.mkv");
        let to = root().join("Arrival (2016)\\arrival.mkv");
        fs.insert_file(&from, vec![1, 2, 3]);
        let reference = library_ref(&from, &to);
        let plan = plan(
            vec![move_file(&from, &to, MoveKind::Media)],
            vec![reference.clone()],
        );
        let recorder = Recorder::default();

        let report = RenameExecutor::new(&plan, &root(), &fs, &recorder)
            .execute()
            .unwrap();

        assert_eq!(
            report,
            ExecuteReport {
                moves: 1,
                directories: 1,
                references: 1,
                ..ExecuteReport::default()
            }
        );
        assert_eq!(fs.bytes_at(&to), Some(vec![1, 2, 3]));
        assert!(!fs.exists_entry(&from));
        assert_eq!(recorder.calls(), vec![reference]);
    }

    #[test]
    fn sidecars_follow_media_in_kind_order() {
        let fs = FakeFs::new("C:");
        fs.insert_dir(&root(), None);
        let media = root().join("arrival.mkv");
        let nfo = root().join("arrival.nfo");
        let sub = root().join("arrival.eng.srt");
        let art = root().join("poster.jpg");
        for path in [&media, &nfo, &sub, &art] {
            fs.insert_file(path, vec![7]);
        }
        let dest = root().join("Arrival (2016)");
        let moves = vec![
            move_file(&art, &dest.join("poster.jpg"), MoveKind::Artwork),
            move_file(&sub, &dest.join("arrival.eng.srt"), MoveKind::Subtitle),
            move_file(&nfo, &dest.join("arrival.nfo"), MoveKind::Nfo),
            move_file(&media, &dest.join("arrival.mkv"), MoveKind::Media),
        ];
        let plan = plan(moves, Vec::new());

        let report = RenameExecutor::new(&plan, &root(), &fs, &())
            .execute()
            .unwrap();

        assert_eq!(report.moves, 4);
        let log = fs.log();
        let position = |needle: &str| log.iter().position(|entry| entry == needle).unwrap();
        let media_op = format!(
            "rename:{}->{}",
            media.display(),
            dest.join("arrival.mkv").display()
        );
        let nfo_op = format!(
            "rename:{}->{}",
            nfo.display(),
            dest.join("arrival.nfo").display()
        );
        let sub_op = format!(
            "rename:{}->{}",
            sub.display(),
            dest.join("arrival.eng.srt").display()
        );
        let art_op = format!(
            "rename:{}->{}",
            art.display(),
            dest.join("poster.jpg").display()
        );
        assert!(position(&media_op) < position(&nfo_op));
        assert!(position(&nfo_op) < position(&sub_op));
        assert!(position(&sub_op) < position(&art_op));
        assert_eq!(fs.bytes_at(&dest.join("arrival.mkv")), Some(vec![7]));
        assert_eq!(fs.bytes_at(&dest.join("poster.jpg")), Some(vec![7]));
    }

    #[test]
    fn case_only_change_stages_through_a_third_path() {
        let fs = FakeFs::new("C:");
        fs.insert_dir(&root(), None);
        let from = root().join("Movie.mkv");
        let to = root().join("movie.mkv");
        fs.insert_file(&from, vec![9, 9]);
        let plan = plan(vec![move_file(&from, &to, MoveKind::Media)], Vec::new());

        let report = RenameExecutor::new(&plan, &root(), &fs, &())
            .execute()
            .unwrap();

        assert_eq!(report.moves, 1);
        assert_eq!(report.directories, 0);
        assert_eq!(fs.path_of(&to), Some(to.clone()));
        assert_eq!(fs.bytes_at(&to), Some(vec![9, 9]));
        let log = fs.log();
        let renames: Vec<_> = log
            .iter()
            .filter(|entry| entry.starts_with("rename:"))
            .collect();
        assert_eq!(
            renames.len(),
            2,
            "expected a staged two-step rename: {renames:?}"
        );
    }

    #[test]
    fn existing_target_is_refused_without_any_write() {
        let fs = FakeFs::new("C:");
        fs.insert_dir(&root(), None);
        let from = root().join("arrival.mkv");
        let to = root().join("dest.mkv");
        fs.insert_file(&from, vec![1]);
        fs.insert_file(&to, vec![2]);
        let plan = plan(vec![move_file(&from, &to, MoveKind::Media)], Vec::new());

        let error = RenameExecutor::new(&plan, &root(), &fs, &())
            .execute()
            .unwrap_err();

        assert_eq!(error, ExecuteError::TargetExists(to.clone()));
        assert!(fs.log().is_empty());
        assert_eq!(fs.bytes_at(&from), Some(vec![1]));
        assert_eq!(fs.bytes_at(&to), Some(vec![2]));
    }

    #[test]
    fn cross_volume_move_copies_verifies_size_then_deletes_source() {
        let fs = FakeFs::new("C:");
        fs.insert_dir(&root(), None);
        let dest_dir = root().join("Other Volume");
        fs.insert_dir(&dest_dir, Some("D:"));
        let from = root().join("arrival.mkv");
        let to = dest_dir.join("arrival.mkv");
        fs.insert_file(&from, vec![3; 64]);
        let plan = plan(vec![move_file(&from, &to, MoveKind::Media)], Vec::new());

        let report = RenameExecutor::new(&plan, &root(), &fs, &())
            .execute()
            .unwrap();

        assert_eq!(report.copies, 1);
        assert_eq!(report.moves, 1);
        assert_eq!(fs.bytes_at(&to), Some(vec![3; 64]));
        assert!(!fs.exists_entry(&from));
        assert!(fs
            .log()
            .contains(&format!("copy:{}->{}", from.display(), to.display())));
        assert!(fs.log().contains(&format!("delete:{}", from.display())));
    }

    #[test]
    fn size_mismatch_rolls_back_the_cross_volume_copy() {
        let fs = FakeFs::new("C:");
        fs.insert_dir(&root(), None);
        let dest_dir = root().join("Other Volume");
        fs.insert_dir(&dest_dir, Some("D:"));
        let from = root().join("arrival.mkv");
        let to = dest_dir.join("arrival.mkv");
        fs.insert_file(&from, vec![4; 32]);
        fs.report_copy_len(31);
        let plan = plan(vec![move_file(&from, &to, MoveKind::Media)], Vec::new());

        let error = RenameExecutor::new(&plan, &root(), &fs, &())
            .execute()
            .unwrap_err();

        let ExecuteError::RolledBack { cause, partial, .. } = error else {
            panic!("expected rollback, got {error:?}");
        };
        assert!(matches!(*cause, ExecuteError::SizeMismatch { .. }));
        assert!(partial.rolled_back);
        assert_eq!(fs.bytes_at(&from), Some(vec![4; 32]));
        assert!(!fs.exists_entry(&to));
    }

    #[test]
    fn failure_after_a_move_reverses_the_journal_in_order() {
        let fs = FakeFs::new("C:");
        fs.insert_dir(&root(), None);
        let media = root().join("arrival.mkv");
        let nfo = root().join("arrival.nfo");
        let art = root().join("poster.jpg");
        for path in [&media, &nfo, &art] {
            fs.insert_file(path, vec![5]);
        }
        let dest = root().join("Arrival (2016)");
        let plan = plan(
            vec![
                move_file(&media, &dest.join("arrival.mkv"), MoveKind::Media),
                move_file(&nfo, &dest.join("arrival.nfo"), MoveKind::Nfo),
                move_file(&art, &dest.join("poster.jpg"), MoveKind::Artwork),
            ],
            Vec::new(),
        );
        // tick 0 creates the destination directory, tick 1 moves the media,
        // tick 2 fails the NFO rename and triggers copy-delete fallback, tick 3
        // fails the fallback copy so rollback must restore the journal.
        fs.fail_at_ticks(&[2, 3]);

        let error = RenameExecutor::new(&plan, &root(), &fs, &())
            .execute()
            .unwrap_err();

        let ExecuteError::RolledBack {
            cause,
            failures,
            partial,
        } = error
        else {
            panic!("expected rollback, got {error:?}");
        };
        assert!(matches!(
            *cause,
            ExecuteError::Io {
                operation: "copy",
                ..
            }
        ));
        assert!(
            failures.is_empty(),
            "unexpected restore failures: {failures:?}"
        );
        assert_eq!(partial.moves, 1);
        assert_eq!(partial.directories, 1);
        assert!(partial.rolled_back);
        for path in [&media, &nfo, &art] {
            assert_eq!(
                fs.bytes_at(path),
                Some(vec![5]),
                "missing {}",
                path.display()
            );
        }
        assert!(!fs.exists_entry(&dest));
    }

    #[test]
    fn reference_updates_are_recorded_and_inverted_on_rollback() {
        let fs = FakeFs::new("C:");
        fs.insert_dir(&root(), None);
        let from = root().join("arrival.mkv");
        let to = root().join("Arrival.mkv");
        fs.insert_file(&from, vec![6]);
        let nfo = root().join("arrival.nfo");
        let new_nfo = root().join("Arrival.nfo");
        fs.insert_file(&nfo, vec![6]);
        let library = library_ref(&from, &to);
        let artwork = artwork_ref(
            &new_nfo,
            &root().join("poster.jpg"),
            &root().join("poster2.jpg"),
        );
        let plan = plan(
            vec![
                move_file(&from, &to, MoveKind::Media),
                move_file(&nfo, &new_nfo, MoveKind::Nfo),
            ],
            vec![library.clone(), artwork.clone()],
        );

        let recorder = Recorder::default();
        let report = RenameExecutor::new(&plan, &root(), &fs, &recorder)
            .execute()
            .unwrap();
        assert_eq!(report.references, 2);
        assert_eq!(recorder.calls(), vec![library.clone(), artwork.clone()]);

        // Recreate the source state and fail the second reference update.
        let fs2 = FakeFs::new("C:");
        fs2.insert_dir(&root(), None);
        fs2.insert_file(&from, vec![6]);
        fs2.insert_file(&nfo, vec![6]);
        let recorder2 = Recorder::failing_on(1);
        let error = RenameExecutor::new(&plan, &root(), &fs2, &recorder2)
            .execute()
            .unwrap_err();
        assert!(matches!(error, ExecuteError::RolledBack { .. }));
        assert_eq!(
            recorder2.calls(),
            vec![library.clone(), artwork.clone(), invert(&library)]
        );
        assert_eq!(fs2.bytes_at(&from), Some(vec![6]));
        assert_eq!(fs2.bytes_at(&nfo), Some(vec![6]));
    }

    #[test]
    fn targets_and_sources_outside_root_are_refused() {
        let outside = PathBuf::from(r"C:\elsewhere\clip.mkv");
        let inside = root().join("clip.mkv");
        let fs = FakeFs::new("C:");
        fs.insert_dir(&root(), None);
        fs.insert_file(&inside, vec![1]);
        fs.insert_file(&outside, vec![1]);

        let bad_target = plan(
            vec![move_file(&inside, &outside, MoveKind::Media)],
            Vec::new(),
        );
        assert_eq!(
            RenameExecutor::new(&bad_target, &root(), &fs, &()).execute(),
            Err(ExecuteError::OutsideRoot(outside.clone()))
        );

        let bad_source = plan(
            vec![move_file(
                &outside,
                &root().join("clip2.mkv"),
                MoveKind::Media,
            )],
            Vec::new(),
        );
        assert_eq!(
            RenameExecutor::new(&bad_source, &root(), &fs, &())
                .execute()
                .unwrap_err(),
            ExecuteError::OutsideRoot(outside)
        );
        assert!(fs.log().is_empty());
    }

    #[test]
    fn dry_run_plans_without_writing_and_execute_refuses_dry_run_plans() {
        let fs = FakeFs::new("C:");
        fs.insert_dir(&root(), None);
        let from = root().join("clip.mkv");
        let to = root().join("Clip (2020)\\clip.mkv");
        fs.insert_file(&from, vec![1]);
        let mut plan = plan(vec![move_file(&from, &to, MoveKind::Media)], Vec::new());
        plan.dry_run = true;

        let report = RenameExecutor::new(&plan, &root(), &fs, &())
            .dry_run()
            .unwrap();
        assert!(report.dry_run);
        assert_eq!(report.moves, 1);
        assert_eq!(report.directories, 1);
        assert!(fs.log().is_empty());
        assert!(fs.exists_entry(&from));

        assert_eq!(
            RenameExecutor::new(&plan, &root(), &fs, &())
                .execute()
                .unwrap_err(),
            ExecuteError::InvalidPlan(
                "plan is marked dry-run; clear the flag before executing".into()
            )
        );
    }

    #[test]
    fn cross_volume_fallback_copies_when_rename_fails() {
        let fs = FakeFs::new("C:");
        fs.insert_dir(&root(), None);
        let from = root().join("arrival.mkv");
        let to = root().join("Arrival (2016)\\arrival.mkv");
        fs.insert_file(&from, vec![8; 16]);
        fs.fail_renames();
        let plan = plan(vec![move_file(&from, &to, MoveKind::Media)], Vec::new());

        let report = RenameExecutor::new(&plan, &root(), &fs, &())
            .execute()
            .unwrap();

        assert_eq!(report.moves, 1);
        assert_eq!(report.copies, 1);
        assert_eq!(fs.bytes_at(&to), Some(vec![8; 16]));
        assert!(!fs.exists_entry(&from));
        assert!(fs.log().iter().any(|entry| entry.starts_with("copy:")));
    }

    #[test]
    fn real_filesystem_executes_and_rolls_back_in_temp_dir() {
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("nova-rename-exec-{id}"));
        std::fs::create_dir_all(&base).unwrap();
        let from = base.join("arrival.mkv");
        let to = base.join("Movies\\Arrival (2016).mkv");
        std::fs::write(&from, b"media").unwrap();

        let first_plan = plan(vec![move_file(&from, &to, MoveKind::Media)], Vec::new());
        let report = RenameExecutor::new(&first_plan, &base, &RealFileSystem, &())
            .execute()
            .unwrap();
        assert_eq!(report.moves, 1);
        assert!(!from.exists());
        assert_eq!(std::fs::read(&to).unwrap(), b"media");

        // Rollback path: fail the reference update after a successful move.
        let from2 = base.join("a.nfo");
        let to2 = base.join("Movies\\a.nfo");
        std::fs::write(&from2, b"nfo").unwrap();
        let rollback_plan = plan(
            vec![move_file(&from2, &to2, MoveKind::Nfo)],
            vec![library_ref(&from2, &to2)],
        );
        let err = RenameExecutor::new(
            &rollback_plan,
            &base,
            &RealFileSystem,
            &|_: &ReferenceUpdate| Err("boom".into()),
        )
        .execute()
        .unwrap_err();
        assert!(matches!(err, ExecuteError::RolledBack { .. }));
        assert_eq!(std::fs::read(&from2).unwrap(), b"nfo");
        assert!(!to2.exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn duplicate_targets_are_rejected_before_any_write() {
        let fs = FakeFs::new("C:");
        fs.insert_dir(&root(), None);
        let a = root().join("a.mkv");
        let b = root().join("b.mkv");
        let to = root().join("same.mkv");
        fs.insert_file(&a, vec![1]);
        fs.insert_file(&b, vec![1]);
        let plan = plan(
            vec![
                move_file(&a, &to, MoveKind::Media),
                move_file(&b, &to, MoveKind::Media),
            ],
            Vec::new(),
        );

        assert_eq!(
            RenameExecutor::new(&plan, &root(), &fs, &())
                .execute()
                .unwrap_err(),
            ExecuteError::DuplicateTarget(to)
        );
        assert!(fs.log().is_empty());
    }
}

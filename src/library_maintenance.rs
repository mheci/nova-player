//! UI-free maintenance for the on-disk library index.
//!
//! All operations work on an existing SQLite file; nothing here creates a
//! library, scans files, or reaches the network. Checks return structured
//! issues, backups are staged and renamed atomically, and pruning only removes
//! artwork rows orphaned by a deleted item.

use std::error::Error as StdError;
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rusqlite::{params, Connection, OpenFlags};

use crate::library_db::{MIGRATIONS, SCHEMA_VERSION};

const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";
/// A single prune call never touches more artwork rows than this.
const MAX_PRUNE_BATCH: usize = 1000;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Database(rusqlite::Error),
    Io(std::io::Error),
    Invalid(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => error.fmt(f),
            Self::Io(error) => error.fmt(f),
            Self::Invalid(message) => f.write_str(message),
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::Invalid(_) => None,
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckKind {
    Integrity,
    Quick,
    ForeignKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrityIssue {
    pub check: CheckKind,
    pub detail: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntegrityReport {
    pub issues: Vec<IntegrityIssue>,
}

impl IntegrityReport {
    pub fn is_ok(&self) -> bool {
        self.issues.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointReport {
    /// False when the database is not in WAL mode; the counters are then zero.
    pub applied: bool,
    pub busy: i64,
    pub log: i64,
    pub checkpointed: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OptimizeReport {
    pub checkpoint: CheckpointReport,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupReport {
    pub destination: PathBuf,
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaReport {
    pub current: i64,
    pub supported: i64,
}

impl SchemaReport {
    pub fn is_future(&self) -> bool {
        self.current > self.supported
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationAction {
    /// Already applied to this database.
    Noop,
    /// Would be applied by a real migration run.
    Pending,
    /// Written by a newer build; this binary must not touch it.
    Future,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrationStep {
    pub version: i64,
    pub action: MigrationAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneOptions {
    /// Upper bound for rows deleted by one call; values above 1000 are capped.
    pub max_rows: usize,
    /// Remove the files of deleted rows. Off unless the caller asks for it.
    pub delete_files: bool,
}

impl PruneOptions {
    pub fn rows_only(max_rows: usize) -> Self {
        Self {
            max_rows,
            delete_files: false,
        }
    }

    pub fn with_files(max_rows: usize) -> Self {
        Self {
            max_rows,
            delete_files: true,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub rows_deleted: usize,
    pub files_deleted: usize,
    pub files_missing: usize,
    pub failed_paths: Vec<PathBuf>,
}

#[derive(Debug)]
pub struct LibraryMaintenance {
    connection: Connection,
}

impl LibraryMaintenance {
    /// Open an existing SQLite file without creating one, with the default busy timeout.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_existing_with_timeout(path, DEFAULT_BUSY_TIMEOUT)
    }

    /// Open an existing SQLite file and set the timeout used by checkpoint, optimize and backup.
    pub fn open_existing_with_timeout(
        path: impl AsRef<Path>,
        busy_timeout: Duration,
    ) -> Result<Self> {
        let path = path.as_ref();
        validate_existing_file(path)?;
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.busy_timeout(busy_timeout)?;
        // Reading the header/schema here rejects a truncated or malformed file
        // before any maintenance can be attempted.
        let _: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        connection.execute_batch("PRAGMA foreign_keys = ON;")?;
        Ok(Self { connection })
    }

    /// Run all three checks and collect every reported problem.
    pub fn check(&self) -> Result<IntegrityReport> {
        let mut report = IntegrityReport::default();
        collect_issues(&self.connection, &mut report)?;
        Ok(report)
    }

    /// Checkpoint the WAL, truncate it, and run SQLite's opportunistic optimizer.
    pub fn optimize(&self) -> Result<OptimizeReport> {
        let checkpoint = self.checkpoint()?;
        // VACUUM must run outside a transaction; execute_batch provides that.
        self.connection.execute_batch("PRAGMA optimize; VACUUM;")?;
        Ok(OptimizeReport { checkpoint })
    }

    fn checkpoint(&self) -> Result<CheckpointReport> {
        let journal_mode: String = self
            .connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            return Ok(CheckpointReport {
                applied: false,
                busy: 0,
                log: 0,
                checkpointed: 0,
            });
        }
        let (busy, log, checkpointed) =
            self.connection
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })?;
        Ok(CheckpointReport {
            applied: true,
            busy,
            log,
            checkpointed,
        })
    }

    /// Copy the whole database to `destination` via SQLite's online backup API.
    /// An existing destination is refused unless `overwrite` is true.
    pub fn backup(&self, destination: impl AsRef<Path>, overwrite: bool) -> Result<BackupReport> {
        let destination = destination.as_ref();
        if destination.exists() && !overwrite {
            return Err(Error::Invalid(format!(
                "backup destination {} already exists",
                destination.display()
            )));
        }
        let parent = destination
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let staged = staged_path(destination);

        let result = (|| -> Result<BackupReport> {
            let _ = self.checkpoint()?;
            self.connection.backup("main", &staged, None)?;
            let expected_version = self.schema_version()?.current;
            verify_backup(&staged, expected_version)?;
            let bytes = fs::metadata(&staged)?.len();
            fs::rename(&staged, destination)?;
            Ok(BackupReport {
                destination: destination.to_path_buf(),
                bytes,
            })
        })();
        if result.is_err() {
            let _ = fs::remove_file(&staged);
        }
        result
    }

    pub fn schema_version(&self) -> Result<SchemaReport> {
        Ok(SchemaReport {
            current: self.user_version()?,
            supported: SCHEMA_VERSION,
        })
    }

    /// Dry-run plan: no SQL is executed and no schema is invented.
    pub fn migration_plan(&self) -> Result<Vec<MigrationStep>> {
        Ok(plan_migrations(self.user_version()?))
    }

    fn user_version(&self) -> Result<i64> {
        Ok(self
            .connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))?)
    }

    /// Delete up to `max_rows` orphaned artwork rows. Files are only removed
    /// when `delete_files` is explicitly set; items and watch state are untouched.
    pub fn prune(&self, options: PruneOptions) -> Result<PruneReport> {
        let limit = options.max_rows.clamp(1, MAX_PRUNE_BATCH);
        let mut report = PruneReport::default();
        let batch = self.orphan_artwork(limit)?;
        if batch.is_empty() {
            return Ok(report);
        }
        // Single-owner worker: no other thread starts a transaction here.
        let transaction = self.connection.unchecked_transaction()?;
        let mut removed = Vec::new();
        for (id, path) in &batch {
            let changed = transaction.execute(
                "DELETE FROM artwork WHERE id = ?1
                 AND NOT EXISTS (SELECT 1 FROM items WHERE items.id = artwork.item_id)",
                params![id],
            )?;
            if changed != 0 {
                removed.push(path.clone());
            }
        }
        transaction.commit()?;
        report.rows_deleted = removed.len();
        if options.delete_files {
            for path in &removed {
                delete_artwork_file(path, &mut report);
            }
        }
        Ok(report)
    }

    fn orphan_artwork(&self, limit: usize) -> Result<Vec<(i64, String)>> {
        let mut statement = self.connection.prepare(
            "SELECT a.id, a.path FROM artwork AS a
             LEFT JOIN items AS i ON i.id = a.item_id
             WHERE i.id IS NULL
             ORDER BY a.id
             LIMIT ?1",
        )?;
        let rows = statement.query_map(params![limit as i64], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

/// Plan against the embedded migrations only; `future` is reported, never applied.
pub fn plan_migrations(current: i64) -> Vec<MigrationStep> {
    let supported = MIGRATIONS.len() as i64;
    let mut steps: Vec<MigrationStep> = (1..=supported)
        .map(|version| MigrationStep {
            version,
            action: if current >= version {
                MigrationAction::Noop
            } else {
                MigrationAction::Pending
            },
        })
        .collect();
    if current > supported {
        steps.push(MigrationStep {
            version: current,
            action: MigrationAction::Future,
        });
    }
    steps
}

fn validate_existing_file(path: &Path) -> Result<()> {
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(Error::Invalid(format!(
            "{} is not a database file",
            path.display()
        )));
    }
    if metadata.len() < SQLITE_HEADER.len() as u64 {
        return Err(Error::Invalid(format!(
            "{} is too short to be a SQLite database",
            path.display()
        )));
    }
    let mut header = [0u8; 16];
    file.read_exact(&mut header)?;
    if header != *SQLITE_HEADER {
        return Err(Error::Invalid(format!(
            "{} is not a SQLite database",
            path.display()
        )));
    }
    Ok(())
}

fn collect_issues(connection: &Connection, report: &mut IntegrityReport) -> Result<()> {
    for (pragma, check) in [
        ("PRAGMA integrity_check", CheckKind::Integrity),
        ("PRAGMA quick_check", CheckKind::Quick),
    ] {
        let mut statement = connection.prepare(pragma)?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        for row in rows {
            let detail = row?;
            if !detail.eq_ignore_ascii_case("ok") {
                report.issues.push(IntegrityIssue { check, detail });
            }
        }
    }

    let mut statement = connection.prepare("PRAGMA foreign_key_check")?;
    let rows = statement.query_map([], |row| {
        let table: String = row.get(0)?;
        let rowid: Option<i64> = row.get(1)?;
        let parent: Option<String> = row.get(2)?;
        let fkid: i64 = row.get(3)?;
        let rowid = rowid.map_or_else(|| "NULL".into(), |value| value.to_string());
        let parent = parent.unwrap_or_else(|| "NULL".into());
        Ok(format!(
            "table={table} rowid={rowid} parent={parent} fkid={fkid}"
        ))
    })?;
    for row in rows {
        report.issues.push(IntegrityIssue {
            check: CheckKind::ForeignKey,
            detail: row?,
        });
    }
    Ok(())
}

fn verify_backup(path: &Path, expected_version: i64) -> Result<()> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let mut report = IntegrityReport::default();
    collect_issues(&connection, &mut report)?;
    if !report.is_ok() {
        return Err(Error::Invalid(format!(
            "backup failed verification: {:?}",
            report.issues
        )));
    }
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != expected_version {
        return Err(Error::Invalid(format!(
            "backup schema version {version} differs from source {expected_version}"
        )));
    }
    Ok(())
}

fn delete_artwork_file(path: &str, report: &mut PruneReport) {
    let path = PathBuf::from(path);
    match fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() => match fs::remove_file(&path) {
            Ok(()) => report.files_deleted += 1,
            Err(_) => report.failed_paths.push(path),
        },
        Ok(_) => report.failed_paths.push(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => report.files_missing += 1,
        Err(_) => report.failed_paths.push(path),
    }
}

fn staged_path(destination: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut name = destination.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".tmp-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    destination.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library_db::{ItemInput, LibraryDb, SourceInput, WatchState};
    use std::sync::atomic::AtomicU64;

    struct TempDb {
        path: PathBuf,
        dir: PathBuf,
    }

    impl TempDb {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "nova-maintenance-test-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self {
                path: dir.join("library.sqlite3"),
                dir,
            }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn seeded_db(temp: &TempDb, kind: &str) -> i64 {
        let db = LibraryDb::open(temp.path()).unwrap();
        let source = db
            .upsert_source(SourceInput {
                path: "C:\\Media".into(),
                name: None,
                enabled: true,
            })
            .unwrap();
        let item = db
            .upsert_item(ItemInput {
                source_id: source.id,
                path: format!("movie-{kind}.mkv"),
                kind: kind.into(),
                title: None,
            })
            .unwrap();
        db.save_watch_state(
            item.id,
            &WatchState {
                position_seconds: 12.0,
                duration_seconds: Some(100.0),
                playback_speed: 1.0,
                completed: false,
                last_played_at: 1_700_000_000,
            },
        )
        .unwrap();
        item.id
    }

    fn count(connection: &Connection, table: &str) -> i64 {
        connection
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    fn remove_wal_sidecars(path: &Path) {
        for suffix in ["-wal", "-shm"] {
            let mut name = path.as_os_str().to_os_string();
            name.push(suffix);
            let _ = fs::remove_file(PathBuf::from(name));
        }
    }

    #[test]
    fn integrity_check_passes_on_a_healthy_database() {
        let temp = TempDb::new("healthy");
        seeded_db(&temp, "movie");
        let maintenance = LibraryMaintenance::open_existing(temp.path()).unwrap();
        assert!(maintenance.check().unwrap().is_ok());
    }

    #[test]
    fn garbage_truncated_and_damaged_files_are_rejected() {
        let temp = TempDb::new("damaged");
        fs::write(temp.path(), b"not a database at all, not even close").unwrap();
        assert!(LibraryMaintenance::open_existing(temp.path()).is_err());

        let mut truncated = SQLITE_HEADER.to_vec();
        truncated.extend_from_slice(&[0u8; 20]);
        fs::write(temp.path(), &truncated).unwrap();
        assert!(LibraryMaintenance::open_existing(temp.path()).is_err());

        let full = TempDb::new("truncated-body");
        seeded_db(&full, "movie");
        let len = fs::metadata(full.path()).unwrap().len();
        remove_wal_sidecars(full.path());
        let file = fs::OpenOptions::new()
            .write(true)
            .open(full.path())
            .unwrap();
        file.set_len(len / 2).unwrap();
        drop(file);
        assert!(LibraryMaintenance::open_existing(full.path()).is_err());

        // A readable file with a foreign-key violation must open and be reported.
        let inconsistent = TempDb::new("foreign-key");
        seeded_db(&inconsistent, "movie");
        let connection = Connection::open(inconsistent.path()).unwrap();
        connection
            .execute_batch("PRAGMA foreign_keys = OFF;")
            .unwrap();
        connection
            .execute(
                "INSERT INTO artwork (item_id, kind, path) VALUES (99999, 'poster', 'x.png')",
                [],
            )
            .unwrap();
        drop(connection);
        let maintenance = LibraryMaintenance::open_existing(inconsistent.path()).unwrap();
        let report = maintenance.check().unwrap();
        assert!(!report.is_ok());
        assert!(report
            .issues
            .iter()
            .any(|issue| issue.check == CheckKind::ForeignKey));
    }

    #[test]
    fn backup_round_trips_and_refuses_to_overwrite() {
        let temp = TempDb::new("backup");
        let item_id = seeded_db(&temp, "movie");
        let backup_path = temp.dir.join("backup.sqlite3");
        let maintenance = LibraryMaintenance::open_existing(temp.path()).unwrap();

        let report = maintenance.backup(&backup_path, false).unwrap();
        assert_eq!(report.destination, backup_path);
        assert!(report.bytes > 0);
        assert!(matches!(
            maintenance.backup(&backup_path, false),
            Err(Error::Invalid(_))
        ));

        let restored = LibraryDb::open(&backup_path).unwrap();
        assert!(restored.item(item_id).unwrap().is_some());
        assert!(restored.load_watch_state(item_id).unwrap().is_some());
        drop(restored);

        maintenance.backup(&backup_path, true).unwrap();
        assert!(LibraryDb::open(&backup_path)
            .unwrap()
            .item(item_id)
            .unwrap()
            .is_some());
    }

    #[test]
    fn optimize_is_a_noop_for_schema_and_rows() {
        let temp = TempDb::new("optimize");
        seeded_db(&temp, "movie");
        let maintenance =
            LibraryMaintenance::open_existing_with_timeout(temp.path(), Duration::from_millis(250))
                .unwrap();
        let report = maintenance.optimize().unwrap();
        assert!(report.checkpoint.applied);
        assert_eq!(report.checkpoint.busy, 0);
        assert!(maintenance.check().unwrap().is_ok());
        assert_eq!(
            maintenance.schema_version().unwrap().current,
            SCHEMA_VERSION
        );

        let reopened = LibraryDb::open(temp.path()).unwrap();
        assert_eq!(reopened.sources().unwrap().len(), 1);
        assert_eq!(reopened.items().unwrap().len(), 1);
    }

    #[test]
    fn version_report_and_dry_run_plan_list_noops_and_future_versions() {
        let temp = TempDb::new("version");
        seeded_db(&temp, "movie");
        let maintenance = LibraryMaintenance::open_existing(temp.path()).unwrap();
        let report = maintenance.schema_version().unwrap();
        assert_eq!(report.current, SCHEMA_VERSION);
        assert_eq!(report.supported, SCHEMA_VERSION);
        assert!(!report.is_future());
        assert_eq!(
            maintenance.migration_plan().unwrap(),
            vec![
                MigrationStep {
                    version: 1,
                    action: MigrationAction::Noop,
                },
                MigrationStep {
                    version: 2,
                    action: MigrationAction::Noop,
                },
            ]
        );

        drop(maintenance);
        let connection = Connection::open(temp.path()).unwrap();
        connection
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(connection);
        let maintenance = LibraryMaintenance::open_existing(temp.path()).unwrap();
        assert!(maintenance.schema_version().unwrap().is_future());
        assert_eq!(
            maintenance.migration_plan().unwrap(),
            vec![
                MigrationStep {
                    version: 1,
                    action: MigrationAction::Noop,
                },
                MigrationStep {
                    version: 2,
                    action: MigrationAction::Noop,
                },
                MigrationStep {
                    version: 3,
                    action: MigrationAction::Future,
                },
            ]
        );
    }

    #[test]
    fn prune_only_removes_orphan_artwork_and_can_delete_their_files() {
        let temp = TempDb::new("prune");
        let kept_item = seeded_db(&temp, "movie");
        let connection = Connection::open(temp.path()).unwrap();
        connection
            .execute_batch("PRAGMA foreign_keys = OFF;")
            .unwrap();
        connection
            .execute(
                "INSERT INTO artwork (item_id, kind, path) VALUES (?1, 'poster', ?2)",
                params![
                    kept_item,
                    temp.dir.join("kept.png").to_string_lossy().as_ref()
                ],
            )
            .unwrap();
        let orphan_file = temp.dir.join("orphan.png");
        fs::write(&orphan_file, b"orphan").unwrap();
        let orphan_paths = vec![temp.dir.join("missing.png"), orphan_file.clone()];
        for path in &orphan_paths {
            connection
                .execute(
                    "INSERT INTO artwork (item_id, kind, path) VALUES (99999, 'poster', ?1)",
                    params![path.to_string_lossy().as_ref()],
                )
                .unwrap();
        }
        drop(connection);

        let maintenance = LibraryMaintenance::open_existing(temp.path()).unwrap();
        let first = maintenance.prune(PruneOptions::rows_only(1)).unwrap();
        assert_eq!(first.rows_deleted, 1);
        assert_eq!(first.files_deleted, 0);
        assert!(orphan_file.exists());

        let second = maintenance.prune(PruneOptions::with_files(10)).unwrap();
        assert_eq!(second.rows_deleted, 1);
        assert_eq!(second.files_deleted, 1);
        assert_eq!(second.files_missing, 0);
        assert!(second.failed_paths.is_empty());
        assert!(!orphan_file.exists());

        let check = Connection::open(temp.path()).unwrap();
        assert_eq!(count(&check, "artwork"), 1);
        assert_eq!(count(&check, "items"), 1);
        assert_eq!(count(&check, "watch_state"), 1);
        assert_eq!(
            check
                .query_row("SELECT item_id FROM artwork", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            kept_item
        );
        assert!(maintenance.check().unwrap().is_ok());
    }
}

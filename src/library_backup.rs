//! UI-free backup policy and scheduler for the on-disk library index.
//!
//! Decides *when* to back up, what the host should copy and which old backups
//! it may delete. Every time value comes from an injected [`BackupClock`]; the
//! module never reads a clock, opens SQLite, writes a backup or deletes a file.
//! Read-only metadata and directory listings are used to skip unchanged
//! databases and to rotate finished backups. The host executes each
//! [`Effect`], most importantly a plan through `LibraryMaintenance::backup`,
//! and reports the outcome back with the effect's token.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

const DAY_SECS: u64 = 86_400;
const WEEK_SECS: u64 = 7 * DAY_SECS;
/// Retention is bounded: at least the newest backup is always kept.
pub const DEFAULT_MAX_BACKUPS: usize = 7;
pub const MAX_BACKUPS: usize = 64;
const MAX_FAILURES: u32 = 32;
/// Give up re-stamping after this many existing files with the same second.
const MAX_STAMP_BUMPS: u64 = 64;
const MAX_MESSAGE_CHARS: usize = 200;

/// Host-supplied clock. Deadlines and backup names use the same Unix seconds,
/// so a virtual clock drives every test and nothing here reads wall time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BackupClock {
    pub unix_secs: u64,
}

impl BackupClock {
    pub fn new(unix_secs: u64) -> Self {
        Self { unix_secs }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum BackupSchedule {
    /// No automatic backups; explicit requests still work.
    #[default]
    Off,
    Daily,
    Weekly,
    /// Back up when the host reports an exit.
    OnExit,
}

/// User-controlled policy. `destination` is the only directory plans may
/// write into; an empty destination disables planning until the host sets one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackupPolicy {
    pub schedule: BackupSchedule,
    pub max_backups: usize,
    pub destination: PathBuf,
    /// Also produce a settings snapshot path alongside the database backup.
    pub include_settings: bool,
    pub backoff_base_secs: u64,
    pub backoff_max_secs: u64,
}

impl Default for BackupPolicy {
    fn default() -> Self {
        Self {
            schedule: BackupSchedule::Off,
            max_backups: DEFAULT_MAX_BACKUPS,
            destination: PathBuf::new(),
            include_settings: false,
            backoff_base_secs: 60,
            backoff_max_secs: 3_600,
        }
    }
}

impl BackupPolicy {
    /// Clamp counts and backoff bounds so a corrupt or hostile config cannot
    /// delete an unbounded number of files or spin on a zero-second retry.
    pub fn normalized(mut self) -> Self {
        self.max_backups = self.max_backups.clamp(1, MAX_BACKUPS);
        self.backoff_base_secs = self.backoff_base_secs.max(1);
        self.backoff_max_secs = self.backoff_max_secs.max(self.backoff_base_secs);
        self
    }
}

/// Mtime and size of the source database. Equal stamps mean "unchanged", so
/// no backup is planned even when a schedule or a request is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DbStamp {
    pub mtime_secs: u64,
    pub mtime_nanos: u32,
    pub size: u64,
}

impl DbStamp {
    pub fn new(mtime_secs: u64, mtime_nanos: u32, size: u64) -> Self {
        Self {
            mtime_secs,
            mtime_nanos,
            size,
        }
    }

    /// Read-only metadata snapshot; the file is never opened for writing.
    pub fn read(path: &Path) -> io::Result<Self> {
        let metadata = fs::metadata(path)?;
        let modified = metadata.modified()?;
        let (mtime_secs, mtime_nanos) = modified
            .duration_since(UNIX_EPOCH)
            .map(|age| (age.as_secs(), age.subsec_nanos()))
            .unwrap_or_default();
        Ok(Self {
            mtime_secs,
            mtime_nanos,
            size: metadata.len(),
        })
    }
}

/// Why a backup was queued. Order is priority; higher reasons replace lower
/// ones while a request is coalesced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BackupReason {
    Scheduled,
    OnExit,
    Manual,
}

/// A single backup the host should execute with `LibraryMaintenance::backup`.
/// Every path is inside the policy destination and names are generated here;
/// `overwrite` is always false so an existing backup is never clobbered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupPlan {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub overwrite: bool,
    pub settings: Option<PathBuf>,
    pub reason: BackupReason,
    pub stamp: DbStamp,
}

/// Work the host must perform. Nothing here copies, verifies or deletes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    BackupRequested {
        plan: BackupPlan,
        token: u64,
    },
    /// Run `LibraryMaintenance::open_existing(destination).check()` and call
    /// [`BackupScheduler::verify`] with the result.
    VerifyIntegrity {
        destination: PathBuf,
        token: u64,
    },
    DeleteBackup {
        path: PathBuf,
    },
    Failed {
        token: u64,
        message: String,
    },
    Idle {
        /// Earliest next deadline, clamped to `now`; `None` when unarmed.
        next_due: Option<u64>,
    },
}

/// The subset that survives a restart. The host stores this with its settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedBackupState {
    pub last_success_unix_secs: Option<u64>,
    pub last_snapshot: Option<DbStamp>,
    pub consecutive_failures: u32,
    pub retry_at_unix_secs: Option<u64>,
}

#[derive(Debug, Clone)]
struct Active {
    token: u64,
    destination: PathBuf,
}

/// Pure scheduling state machine. At most one backup is in flight and a
/// requested backup is coalesced into a single pending reason.
#[derive(Debug)]
pub struct BackupScheduler {
    source: PathBuf,
    policy: BackupPolicy,
    last_snapshot: Option<DbStamp>,
    last_success_unix_secs: Option<u64>,
    failures: u32,
    retry_at: Option<u64>,
    pending: Option<BackupReason>,
    in_flight: Option<Active>,
    verifying: Option<Active>,
    attempted: Option<DbStamp>,
    token: u64,
    exit_armed: bool,
}

impl BackupScheduler {
    pub fn new(source: PathBuf, policy: BackupPolicy) -> Self {
        Self {
            source,
            policy: policy.normalized(),
            last_snapshot: None,
            last_success_unix_secs: None,
            failures: 0,
            retry_at: None,
            pending: None,
            in_flight: None,
            verifying: None,
            attempted: None,
            token: 0,
            exit_armed: false,
        }
    }

    pub fn policy(&self) -> &BackupPolicy {
        &self.policy
    }

    pub fn source(&self) -> &Path {
        &self.source
    }

    pub fn snapshot(&self) -> PersistedBackupState {
        PersistedBackupState {
            last_success_unix_secs: self.last_success_unix_secs,
            last_snapshot: self.last_snapshot,
            consecutive_failures: self.failures,
            retry_at_unix_secs: self.retry_at,
        }
    }

    pub fn restore(&mut self, persisted: &PersistedBackupState) {
        self.last_success_unix_secs = persisted.last_success_unix_secs;
        self.last_snapshot = persisted.last_snapshot;
        self.failures = persisted.consecutive_failures;
        self.retry_at = persisted.retry_at_unix_secs;
    }

    /// Replace the policy and drop queued work. The host should call `tick`
    /// afterwards; the last successful snapshot and backoff anchor are kept.
    pub fn set_policy(&mut self, policy: BackupPolicy) {
        self.policy = policy.normalized();
        self.pending = None;
        self.exit_armed = false;
        self.retry_at = None;
        self.failures = 0;
    }

    /// Lexical containment: paths under the destination with no `.` or `..`
    /// components. Symlink escapes are the host's responsibility.
    pub fn contains(&self, path: &Path) -> bool {
        if self.policy.destination.as_os_str().is_empty() {
            return false;
        }
        path.strip_prefix(&self.policy.destination)
            .is_ok_and(|relative| {
                relative
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
            })
    }

    pub fn is_idle(&self) -> bool {
        self.in_flight.is_none() && self.verifying.is_none() && self.pending.is_none()
    }

    /// Earliest scheduled, retry or queued deadline, never in the past.
    pub fn next_due(&self, now: BackupClock) -> Option<u64> {
        let scheduled = match self.policy.schedule {
            BackupSchedule::Off => None,
            BackupSchedule::Daily => self
                .last_success_unix_secs
                .map(|last| last.saturating_add(DAY_SECS)),
            BackupSchedule::Weekly => self
                .last_success_unix_secs
                .map(|last| last.saturating_add(WEEK_SECS)),
            BackupSchedule::OnExit => self.exit_armed.then_some(now.unix_secs),
        };
        self.retry_at
            .into_iter()
            .chain(self.pending.map(|_| now.unix_secs))
            .chain(scheduled)
            .min()
            .map(|due| due.max(now.unix_secs))
    }

    /// Explicit request. Coalesces with queued work and outranks a scheduled
    /// one, but never overlaps a backup or verification already in flight.
    pub fn request_now(&mut self, now: BackupClock) -> Vec<Effect> {
        self.queue(BackupReason::Manual);
        self.tick(now)
    }

    /// Arm an exit backup regardless of the schedule.
    pub fn on_exit(&mut self, now: BackupClock) -> Vec<Effect> {
        self.exit_armed = true;
        self.queue(BackupReason::OnExit);
        self.tick(now)
    }

    /// Compute the schedule, skip unchanged databases and issue at most one
    /// plan. The host calls this on startup and on every wake-up.
    pub fn tick(&mut self, now: BackupClock) -> Vec<Effect> {
        let mut effects = Vec::new();
        if self.retry_at.is_some_and(|at| at <= now.unix_secs) {
            self.retry_at = None;
        }
        if self.in_flight.is_some()
            || self.verifying.is_some()
            || self.policy.destination.as_os_str().is_empty()
        {
            effects.push(Effect::Idle {
                next_due: self.next_due(now),
            });
            return effects;
        }

        let scheduled = match self.policy.schedule {
            BackupSchedule::Off | BackupSchedule::OnExit => false,
            BackupSchedule::Daily => self
                .last_success_unix_secs
                .is_none_or(|last| now.unix_secs >= last.saturating_add(DAY_SECS)),
            BackupSchedule::Weekly => self
                .last_success_unix_secs
                .is_none_or(|last| now.unix_secs >= last.saturating_add(WEEK_SECS)),
        };
        if scheduled {
            self.queue(BackupReason::Scheduled);
        }

        let Some(reason) = self.pending else {
            effects.push(Effect::Idle {
                next_due: self.next_due(now),
            });
            return effects;
        };
        if self.retry_at.is_some() {
            effects.push(Effect::Idle {
                next_due: self.next_due(now),
            });
            return effects;
        }

        let Ok(snapshot) = DbStamp::read(&self.source) else {
            effects.push(Effect::Idle {
                next_due: self.next_due(now),
            });
            return effects;
        };
        if self.last_snapshot == Some(snapshot) {
            // Nothing changed since the last successful backup. Re-arm the
            // interval from this check so an idle library does not spin.
            self.pending = None;
            self.last_success_unix_secs = Some(now.unix_secs);
            effects.push(Effect::Idle {
                next_due: self.next_due(now),
            });
            return effects;
        }

        let Some((destination, stamp_secs)) = self.unique_destination(now.unix_secs) else {
            self.pending = None;
            effects.push(Effect::Idle { next_due: None });
            return effects;
        };
        let settings = self
            .policy
            .include_settings
            .then(|| self.contained_name(&format!("settings-{}.json", stamp_name(stamp_secs))))
            .flatten();
        self.token = self.token.wrapping_add(1);
        let token = self.token;
        let plan = BackupPlan {
            source: self.source.clone(),
            destination: destination.clone(),
            overwrite: false,
            settings,
            reason,
            stamp: snapshot,
        };
        self.pending = None;
        self.exit_armed = false;
        self.attempted = Some(snapshot);
        self.in_flight = Some(Active { token, destination });
        effects.push(Effect::BackupRequested { plan, token });
        effects.push(Effect::Idle {
            next_due: self.next_due(now),
        });
        effects
    }

    /// The host finished `LibraryMaintenance::backup`. Request integrity
    /// verification before the backup is accepted. Stale tokens are ignored.
    pub fn backup_finished(&mut self, token: u64, _now: BackupClock) -> Vec<Effect> {
        let Some(active) = self.in_flight.take_if(|active| active.token == token) else {
            return Vec::new();
        };
        self.verifying = Some(active.clone());
        vec![Effect::VerifyIntegrity {
            destination: active.destination,
            token,
        }]
    }

    /// The host could not create the backup. Arm exponential backoff.
    pub fn backup_failed(
        &mut self,
        token: u64,
        message: impl Into<String>,
        now: BackupClock,
    ) -> Vec<Effect> {
        if self
            .in_flight
            .take_if(|active| active.token == token)
            .is_none()
        {
            return Vec::new();
        }
        vec![self.fail(token, message, now)]
    }

    /// Report the result of the requested integrity check. Only a verified
    /// backup counts as a success and rotates the retention window.
    pub fn verify(&mut self, token: u64, ok: bool, now: BackupClock) -> Vec<Effect> {
        let Some(active) = self.verifying.take_if(|active| active.token == token) else {
            return Vec::new();
        };
        if !ok {
            let mut effects = vec![Effect::DeleteBackup {
                path: active.destination,
            }];
            effects.push(self.fail(token, "backup failed integrity verification", now));
            return effects;
        }
        self.last_snapshot = self.attempted.take();
        self.last_success_unix_secs = Some(now.unix_secs);
        self.failures = 0;
        self.retry_at = None;
        self.rotation()
    }

    fn queue(&mut self, reason: BackupReason) {
        self.pending = Some(self.pending.map_or(reason, |pending| pending.max(reason)));
    }

    fn fail(&mut self, token: u64, message: impl Into<String>, now: BackupClock) -> Effect {
        self.failures = self.failures.saturating_add(1).min(MAX_FAILURES);
        let shift = self.failures.saturating_sub(1).min(31);
        let delay = self
            .policy
            .backoff_base_secs
            .saturating_mul(1u64 << shift)
            .min(self.policy.backoff_max_secs);
        self.retry_at = Some(now.unix_secs.saturating_add(delay));
        self.attempted = None;
        Effect::Failed {
            token,
            message: safe_message(&message.into()),
        }
    }

    fn contained_name(&self, name: &str) -> Option<PathBuf> {
        let mut parts = Path::new(name).components();
        if matches!(
            (parts.next(), parts.next()),
            (Some(Component::Normal(_)), None)
        ) {
            Some(self.policy.destination.join(name))
        } else {
            None
        }
    }

    fn unique_destination(&self, mut secs: u64) -> Option<(PathBuf, u64)> {
        for _ in 0..MAX_STAMP_BUMPS {
            let name = format!("library-{}.sqlite3", stamp_name(secs));
            let path = self.contained_name(&name)?;
            if !path.exists() {
                return Some((path, secs));
            }
            secs = secs.saturating_add(1);
        }
        None
    }

    /// Emit deletions for the oldest backups above `max_backups`, plus their
    /// settings companions. Only files matching our exact backup name count.
    fn rotation(&self) -> Vec<Effect> {
        let Ok(entries) = fs::read_dir(&self.policy.destination) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| is_backup_name(name))
            .collect();
        // Names are fixed-width, so lexical order is chronological order.
        names.sort();
        let excess = names.len().saturating_sub(self.policy.max_backups);
        names
            .into_iter()
            .take(excess)
            .flat_map(|name| {
                let mut effects = vec![Effect::DeleteBackup {
                    path: self.policy.destination.join(&name),
                }];
                if let Some(companion) = paired_settings_name(&name) {
                    let path = self.policy.destination.join(companion);
                    if path.exists() {
                        effects.push(Effect::DeleteBackup { path });
                    }
                }
                effects
            })
            .collect()
    }
}

/// Convert Unix seconds to a UTC `YYYYMMDD-HHMMSS` stamp without a date crate.
fn stamp_name(unix_secs: u64) -> String {
    let days = (unix_secs / DAY_SECS) as i64;
    let seconds_of_day = unix_secs % DAY_SECS;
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

fn is_backup_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == 31
        && name.starts_with("library-")
        && name.ends_with(".sqlite3")
        && bytes[16] == b'-'
        && bytes[8..16]
            .iter()
            .chain(&bytes[17..23])
            .all(|byte| byte.is_ascii_digit())
}

fn paired_settings_name(backup: &str) -> Option<String> {
    if is_backup_name(backup) {
        Some(format!("settings-{}.json", &backup[8..23]))
    } else {
        None
    }
}

fn safe_message(message: &str) -> String {
    message
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_MESSAGE_CHARS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "nova-backup-test-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn db(&self) -> PathBuf {
            self.path.join("library.sqlite3")
        }

        fn policy(&self) -> BackupPolicy {
            BackupPolicy {
                schedule: BackupSchedule::Daily,
                destination: self.path.clone(),
                ..BackupPolicy::default()
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn clock(secs: u64) -> BackupClock {
        BackupClock::new(secs)
    }

    const T0: u64 = 1_700_000_000;

    fn plan(effects: &[Effect]) -> Option<(&BackupPlan, u64)> {
        effects.iter().find_map(|effect| match effect {
            Effect::BackupRequested { plan, token } => Some((plan, *token)),
            _ => None,
        })
    }

    fn issued(effects: Vec<Effect>) -> (BackupPlan, u64) {
        plan(&effects)
            .map(|(plan, token)| (plan.clone(), token))
            .expect("expected a BackupRequested effect")
    }

    fn complete(scheduler: &mut BackupScheduler, token: u64, now: u64) {
        assert_eq!(scheduler.backup_finished(token, clock(now)).len(), 1);
        scheduler.verify(token, true, clock(now));
    }

    fn deleted(effects: &[Effect]) -> Vec<&Path> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::DeleteBackup { path } => Some(path.as_path()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn daily_and_weekly_schedules_compute_due_and_next_due() {
        let dir = TempDir::new("due");
        fs::write(dir.db(), b"v1").unwrap();
        let mut scheduler = BackupScheduler::new(
            dir.db(),
            BackupPolicy {
                schedule: BackupSchedule::Daily,
                ..dir.policy()
            },
        );
        let (_, token) = issued(scheduler.tick(clock(T0)));
        complete(&mut scheduler, token, T0);
        assert!(plan(&scheduler.tick(clock(T0 + DAY_SECS - 1))).is_none());
        assert_eq!(
            scheduler.next_due(clock(T0 + DAY_SECS - 1)),
            Some(T0 + DAY_SECS)
        );
        fs::write(dir.db(), b"v2 changed").unwrap();
        let (_, token) = issued(scheduler.tick(clock(T0 + DAY_SECS)));
        complete(&mut scheduler, token, T0 + DAY_SECS);

        scheduler.set_policy(BackupPolicy {
            schedule: BackupSchedule::Weekly,
            ..dir.policy()
        });
        assert!(plan(&scheduler.tick(clock(T0 + DAY_SECS + WEEK_SECS - 1))).is_none());
        fs::write(dir.db(), b"v3 changed again").unwrap();
        assert!(plan(&scheduler.tick(clock(T0 + DAY_SECS + WEEK_SECS))).is_some());
    }

    #[test]
    fn off_has_no_automatic_plan_and_on_exit_forces_one() {
        let dir = TempDir::new("off-exit");
        fs::write(dir.db(), b"v1").unwrap();
        let mut off = BackupScheduler::new(
            dir.db(),
            BackupPolicy {
                schedule: BackupSchedule::Off,
                ..dir.policy()
            },
        );
        assert!(plan(&off.tick(clock(T0))).is_none());
        assert_eq!(off.next_due(clock(T0)), None);
        // An explicit request still works when the schedule is off.
        assert!(plan(&off.request_now(clock(T0))).is_some());

        let mut exit = BackupScheduler::new(
            dir.db(),
            BackupPolicy {
                schedule: BackupSchedule::OnExit,
                ..dir.policy()
            },
        );
        assert!(plan(&exit.tick(clock(T0))).is_none());
        let (_, token) = issued(exit.on_exit(clock(T0)));
        assert!(plan(&exit.tick(clock(T0))).is_none(), "no duplicate plan");
        let effects = exit.backup_finished(token, clock(T0));
        assert!(matches!(
            effects.as_slice(),
            [Effect::VerifyIntegrity { token: t, .. }] if *t == token
        ));
    }

    #[test]
    fn unchanged_database_is_skipped_and_a_change_triggers_again() {
        let dir = TempDir::new("unchanged");
        fs::write(dir.db(), b"v1").unwrap();
        let mut scheduler = BackupScheduler::new(dir.db(), dir.policy());
        let (_, token) = issued(scheduler.tick(clock(T0)));
        complete(&mut scheduler, token, T0);

        let effects = scheduler.request_now(clock(T0 + 10));
        assert!(plan(&effects).is_none());
        assert_eq!(scheduler.next_due(clock(T0 + 10)), Some(T0 + 10 + DAY_SECS));

        fs::write(dir.db(), b"a different, longer value").unwrap();
        let (next, _) = issued(scheduler.request_now(clock(T0 + 20)));
        assert_eq!(next.stamp.size, b"a different, longer value".len() as u64);
    }

    #[test]
    fn rotation_deletes_only_oldest_matching_backups() {
        let dir = TempDir::new("rotation");
        fs::write(dir.db(), b"v1").unwrap();
        let names: Vec<String> = [
            "20230101-000000",
            "20230102-000000",
            "20230103-000000",
            "20230104-000000",
            "20230105-000000",
        ]
        .iter()
        .map(|stamp| format!("library-{stamp}.sqlite3"))
        .collect();
        for name in &names {
            fs::write(dir.path().join(name), b"old").unwrap();
        }
        fs::write(dir.path().join("settings-20230101-000000.json"), b"old").unwrap();
        fs::write(dir.path().join("notes.txt"), b"keep").unwrap();
        fs::write(dir.path().join("library-20230106-00000.sqlite3"), b"keep").unwrap();

        let mut scheduler = BackupScheduler::new(
            dir.db(),
            BackupPolicy {
                max_backups: 2,
                ..dir.policy()
            },
        );
        let (new_plan, token) = issued(scheduler.tick(clock(T0)));
        fs::write(&new_plan.destination, b"new").unwrap();
        let effects = {
            scheduler.backup_finished(token, clock(T0));
            scheduler.verify(token, true, clock(T0))
        };
        let removed = deleted(&effects);
        assert_eq!(
            removed,
            [
                dir.path().join(&names[0]).as_path(),
                dir.path().join("settings-20230101-000000.json").as_path(),
                dir.path().join(&names[1]).as_path(),
                dir.path().join(&names[2]).as_path(),
                dir.path().join(&names[3]).as_path(),
            ]
        );
        // Nothing is deleted until the host executes the effects.
        assert!(dir.path().join(&names[0]).exists());
        assert!(dir.path().join("notes.txt").exists());
    }

    #[test]
    fn retention_bounds_are_clamped_and_the_newest_backup_is_kept() {
        let dir = TempDir::new("bounds");
        fs::write(dir.db(), b"v1").unwrap();
        for secs in [T0 - 300, T0 - 200, T0 - 100] {
            fs::write(
                dir.path()
                    .join(format!("library-{}.sqlite3", stamp_name(secs))),
                b"old",
            )
            .unwrap();
        }
        let mut tight = BackupScheduler::new(
            dir.db(),
            BackupPolicy {
                max_backups: 0,
                backoff_base_secs: 0,
                backoff_max_secs: 0,
                ..dir.policy()
            },
        );
        assert_eq!(tight.policy().max_backups, 1);
        assert_eq!(tight.policy().backoff_base_secs, 1);
        assert_eq!(tight.policy().backoff_max_secs, 1);
        let (newest, token) = issued(tight.tick(clock(T0)));
        fs::write(&newest.destination, b"new").unwrap();
        let effects = {
            tight.backup_finished(token, clock(T0));
            tight.verify(token, true, clock(T0))
        };
        assert_eq!(deleted(&effects).len(), 3, "all older backups rotate out");

        let mut loose = BackupScheduler::new(
            dir.db(),
            BackupPolicy {
                max_backups: usize::MAX,
                ..dir.policy()
            },
        );
        assert_eq!(loose.policy().max_backups, MAX_BACKUPS);
        fs::write(dir.db(), b"changed size").unwrap();
        let (_, token) = issued(loose.tick(clock(T0 + 1)));
        let effects = {
            loose.backup_finished(token, clock(T0 + 1));
            loose.verify(token, true, clock(T0 + 1))
        };
        assert!(deleted(&effects).is_empty());
    }

    #[test]
    fn naming_is_utc_and_collisions_bump_the_stamp() {
        assert_eq!(stamp_name(T0), "20231114-221320");
        assert_eq!(stamp_name(0), "19700101-000000");
        let dir = TempDir::new("naming");
        fs::write(dir.db(), b"v1").unwrap();
        fs::write(
            dir.path().join("library-20231114-221320.sqlite3"),
            b"existing",
        )
        .unwrap();
        let mut scheduler = BackupScheduler::new(
            dir.db(),
            BackupPolicy {
                include_settings: true,
                ..dir.policy()
            },
        );
        let (plan, _) = issued(scheduler.tick(clock(T0)));
        assert_eq!(
            plan.destination.file_name().unwrap(),
            "library-20231114-221321.sqlite3"
        );
        assert_eq!(
            plan.settings.as_ref().unwrap().file_name().unwrap(),
            "settings-20231114-221321.json"
        );
    }

    #[test]
    fn plans_and_paths_stay_inside_the_destination() {
        let dir = TempDir::new("containment");
        fs::write(dir.db(), b"v1").unwrap();
        let mut scheduler = BackupScheduler::new(
            dir.db(),
            BackupPolicy {
                include_settings: true,
                ..dir.policy()
            },
        );
        let (plan, _) = issued(scheduler.tick(clock(T0)));
        assert!(scheduler.contains(&plan.destination));
        assert!(scheduler.contains(plan.settings.as_ref().unwrap()));
        assert!(!scheduler.contains(&dir.path().join("../outside.sqlite3")));
        assert!(!scheduler.contains(Path::new(r"C:\elsewhere\library.sqlite3")));
        for path in [&plan.destination, plan.settings.as_ref().unwrap()] {
            let relative = path.strip_prefix(dir.path()).unwrap();
            assert!(relative
                .components()
                .all(|part| matches!(part, Component::Normal(_))));
        }
    }

    #[test]
    fn settings_include_flag_controls_the_settings_plan() {
        let dir = TempDir::new("settings-flag");
        fs::write(dir.db(), b"v1").unwrap();
        let mut scheduler = BackupScheduler::new(dir.db(), dir.policy());
        let (plan, token) = issued(scheduler.request_now(clock(T0)));
        assert_eq!(plan.settings, None);
        complete(&mut scheduler, token, T0);

        scheduler.set_policy(BackupPolicy {
            include_settings: true,
            ..dir.policy()
        });
        fs::write(dir.db(), b"changed size").unwrap();
        let (plan, _) = issued(scheduler.request_now(clock(T0 + 1)));
        let settings = plan.settings.unwrap();
        assert_eq!(
            settings.file_name().unwrap(),
            "settings-20231114-221321.json"
        );
        assert!(scheduler.contains(&settings));
    }

    #[test]
    fn failures_back_off_and_successful_verification_clears_it() {
        let dir = TempDir::new("backoff");
        fs::write(dir.db(), b"v1").unwrap();
        let mut scheduler = BackupScheduler::new(
            dir.db(),
            BackupPolicy {
                backoff_base_secs: 60,
                backoff_max_secs: 300,
                ..dir.policy()
            },
        );
        let (_, token) = issued(scheduler.tick(clock(T0)));
        let effects = scheduler.backup_failed(token, "disk full\nwith control", clock(T0));
        assert!(matches!(
            effects.as_slice(),
            [Effect::Failed { message, .. }] if message == "disk fullwith control"
        ));
        assert_eq!(scheduler.next_due(clock(T0)), Some(T0 + 60));
        assert!(plan(&scheduler.tick(clock(T0 + 59))).is_none());
        let (_, token) = issued(scheduler.tick(clock(T0 + 60)));

        // A failed integrity check also deletes the bad backup and backs off
        // with the doubled delay.
        scheduler.backup_finished(token, clock(T0 + 60));
        let effects = scheduler.verify(token, false, clock(T0 + 60));
        assert_eq!(
            deleted(&effects),
            [dir.path().join("library-20231114-221420.sqlite3").as_path()]
        );
        assert_eq!(scheduler.next_due(clock(T0 + 60)), Some(T0 + 60 + 120));
        assert!(plan(&scheduler.tick(clock(T0 + 60 + 119))).is_none());
        let (_, token) = issued(scheduler.tick(clock(T0 + 60 + 120)));
        complete(&mut scheduler, token, T0 + 60 + 120);
        assert_eq!(scheduler.snapshot().consecutive_failures, 0);
        assert_eq!(scheduler.retry_at, None);

        // Stale tokens never move the state.
        let stale = scheduler.backup_failed(token, "late", clock(T0 + 300));
        assert!(stale.is_empty());
        assert!(scheduler.verify(token, false, clock(T0 + 300)).is_empty());
        assert_eq!(scheduler.snapshot().consecutive_failures, 0);
        assert!(scheduler.is_idle());
    }

    #[test]
    fn persisted_state_restores_unchanged_skip_and_backoff() {
        let dir = TempDir::new("persisted");
        fs::write(dir.db(), b"v1").unwrap();
        let persisted = PersistedBackupState {
            last_success_unix_secs: Some(T0),
            last_snapshot: Some(DbStamp::read(&dir.db()).unwrap()),
            consecutive_failures: 2,
            retry_at_unix_secs: None,
        };
        let mut scheduler = BackupScheduler::new(dir.db(), dir.policy());
        scheduler.restore(&persisted);
        assert_eq!(scheduler.snapshot(), persisted);
        // An explicit request still skips an unchanged database.
        assert!(
            plan(&scheduler.request_now(clock(T0 + 1))).is_none(),
            "unchanged"
        );
        assert_eq!(scheduler.next_due(clock(T0 + 1)), Some(T0 + 1 + DAY_SECS));

        // Backoff survives a restart.
        let restored = PersistedBackupState {
            retry_at_unix_secs: Some(T0 + 121),
            ..persisted
        };
        let mut backed_off = BackupScheduler::new(dir.db(), dir.policy());
        backed_off.restore(&restored);
        assert_eq!(backed_off.next_due(clock(T0 + 1)), Some(T0 + 121));
        assert!(plan(&backed_off.tick(clock(T0 + 120))).is_none());

        fs::write(dir.db(), b"different size").unwrap();
        let (_, token) = issued(backed_off.request_now(clock(T0 + 121)));
        let effects = backed_off.backup_failed(token, "still failing", clock(T0 + 121));
        assert!(matches!(effects.as_slice(), [Effect::Failed { .. }]));
        assert_eq!(backed_off.snapshot().consecutive_failures, 3);
        assert_eq!(backed_off.next_due(clock(T0 + 121)), Some(T0 + 121 + 240));
    }
}

//! UI-free background update service.
//!
//! One worker thread owns the update state: when to check, what was offered,
//! and how a download is staged. The host sends bounded [`Command`]s, drains
//! [`Event`]s and maps them to its own [`crate::update_notification::UpdateNotifier`]
//! through [`Transition`] — this module never renders, opens, installs or
//! executes anything.
//!
//! Checks go through [`ReleaseChecker`] (the production adapter calls
//! [`crate::update_transport::check_latest`]); downloads go through the existing
//! [`crate::update_install::DownloadTransport`]. All time comes from an injected
//! [`Clock`], all host facts from [`UpdaterPolicy`], and persisted bytes are the
//! secret-free [`PersistedUpdateState`] snapshot. Transport error text is never
//! stored or forwarded: failures are fixed [`FailureClass`] values.

use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::update_check::{self, CheckResult, ReleasePreference, UpdateError, UpdatePlan, Version};
use crate::update_install::{
    self, DownloadControl, Environment, FetchError, FetchRequest, InstallError, InstallPolicy,
    PlanContext, RetryPolicy,
};
use crate::update_notification::PersistedUpdateState;

/// Bound on queued commands; `try_*` methods report overflow instead of blocking.
pub const COMMAND_CAPACITY: usize = 8;
/// Wake-up granularity for due automatic checks. All timing decisions use the
/// injected clock; this only bounds how long a new command waits.
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const MAX_CHECKSUM_BYTES: u64 = 64 * 1024;
const MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
const DEFAULT_CHUNK_BYTES: u64 = 8 * 1024 * 1024;

// ------------------------------------------------------------- safe errors

/// Fixed, displayable failure categories. No URL, header, token or transport
/// text can reach an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    Transport,
    Protocol,
    Rejected,
    Verification,
    Canceled,
}

impl fmt::Display for FailureClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Transport => "the update request failed",
            Self::Protocol => "the update response could not be read",
            Self::Rejected => "the update was rejected by the current policy",
            Self::Verification => "the downloaded file failed verification",
            Self::Canceled => "the update was canceled",
        };
        f.write_str(text)
    }
}

impl std::error::Error for FailureClass {}

impl From<FailureClass> for UpdateError {
    fn from(class: FailureClass) -> Self {
        match class {
            FailureClass::Transport | FailureClass::Canceled => Self::Http,
            FailureClass::Protocol => Self::InvalidJson,
            FailureClass::Rejected => Self::NoRelease,
            FailureClass::Verification => Self::CorruptChecksums,
        }
    }
}

impl From<UpdateError> for FailureClass {
    fn from(error: UpdateError) -> Self {
        match error {
            UpdateError::Http => Self::Transport,
            UpdateError::InvalidJson => Self::Protocol,
            _ => Self::Rejected,
        }
    }
}

fn from_install_error(error: InstallError) -> FailureClass {
    match error {
        InstallError::Transport
        | InstallError::RetryExhausted
        | InstallError::HttpStatus {
            status: 429 | 500..=599,
        } => FailureClass::Transport,
        InstallError::ChecksumMismatch | InstallError::SizeMismatch => FailureClass::Verification,
        InstallError::CorruptChecksums | InstallError::MissingChecksum => FailureClass::Protocol,
        _ => FailureClass::Rejected,
    }
}

// ------------------------------------------------------------- boundaries

/// Injected wall clock. The service never reads the system clock itself.
pub trait Clock: Send + Sync {
    fn unix_secs(&self) -> u64;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn unix_secs(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }
}

/// Injected release check. The only production implementation delegates to the
/// fixed-endpoint, credential-free transport.
pub trait ReleaseChecker: Send + Sync {
    fn check(
        &self,
        current: &Version,
        preference: ReleasePreference,
        ignored: &[String],
        now: u64,
    ) -> Result<UpdatePlan, UpdateError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct GithubReleaseChecker;

impl ReleaseChecker for GithubReleaseChecker {
    fn check(
        &self,
        current: &Version,
        preference: ReleasePreference,
        ignored: &[String],
        now: u64,
    ) -> Result<UpdatePlan, UpdateError> {
        crate::update_transport::check_latest(current, preference, ignored, now)
    }
}

/// Host-supplied policy and environment. Downloading is a user action, so the
/// install plan is always prepared with confirmation; nothing is executed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdaterPolicy {
    pub current: Version,
    pub preference: ReleasePreference,
    pub check_interval: Duration,
    pub startup_delay: Duration,
    pub snooze_duration: Duration,
    pub backoff_base: Duration,
    pub backoff_max: Duration,
    pub chunk_size: u64,
    pub environment: Environment,
    /// Expanded folder for the verified installer. `None` keeps the plan's
    /// placeholder path (used by tests).
    pub download_dir: Option<PathBuf>,
}

impl Default for UpdaterPolicy {
    fn default() -> Self {
        Self {
            current: Version::current(),
            preference: ReleasePreference::default(),
            check_interval: Duration::from_secs(update_check::CHECK_INTERVAL_SECS),
            startup_delay: Duration::from_secs(60),
            snooze_duration: Duration::from_secs(6 * 60 * 60),
            backoff_base: Duration::from_secs(60),
            backoff_max: Duration::from_secs(update_check::CHECK_INTERVAL_SECS),
            chunk_size: DEFAULT_CHUNK_BYTES,
            // The host should replace this with real environment facts.
            environment: Environment::windows(10, 0, u64::MAX),
            download_dir: None,
        }
    }
}

// --------------------------------------------------------------- commands

#[derive(Debug)]
pub enum Command {
    CheckNow {
        token: u64,
    },
    SetPolicy {
        token: u64,
        policy: Box<UpdaterPolicy>,
    },
    Download {
        token: u64,
    },
    Cancel {
        token: u64,
    },
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandError {
    QueueFull,
    Shutdown,
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::QueueFull => "the update queue is full; retry shortly",
            Self::Shutdown => "the update service is shut down",
        })
    }
}

impl std::error::Error for CommandError {}

// ----------------------------------------------------------------- events

// A check yields one plan and a download one path, so boxing a rare variant
// would add an allocation to every event.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Checking {
        token: u64,
    },
    Available {
        plan: UpdatePlan,
        token: u64,
    },
    UpToDate {
        token: u64,
    },
    Progress {
        received: u64,
        total: u64,
        token: u64,
    },
    Downloaded {
        path: String,
        version: String,
        token: u64,
    },
    Failed {
        class: FailureClass,
        token: u64,
    },
    Idle {
        next_due: u64,
    },
}

/// Host-facing, UI-free view of an [`Event`]. The host keeps its own notifier
/// and token; the service only reports what changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transition {
    Checking,
    Available(UpdatePlan),
    UpToDate,
    Progress { received: u64, total: u64 },
    Downloaded { version: String, path: String },
    Failed(FailureClass),
    Idle { next_due: u64 },
}

impl Event {
    pub fn transition(&self) -> Transition {
        match self {
            Self::Checking { .. } => Transition::Checking,
            Self::Available { plan, .. } => Transition::Available(plan.clone()),
            Self::UpToDate { .. } => Transition::UpToDate,
            Self::Progress {
                received, total, ..
            } => Transition::Progress {
                received: *received,
                total: *total,
            },
            Self::Downloaded { path, version, .. } => Transition::Downloaded {
                version: version.clone(),
                path: path.clone(),
            },
            Self::Failed { class, .. } => Transition::Failed(*class),
            Self::Idle { next_due } => Transition::Idle {
                next_due: *next_due,
            },
        }
    }
}

impl Transition {
    /// The check outcome a host feeds to `UpdateNotifier::finish_check`. Other
    /// transitions carry no notifier effect and return `None`.
    pub fn check_result(&self, current: &Version) -> Option<Result<CheckResult, UpdateError>> {
        match self {
            Self::Available(plan) => Some(Ok(CheckResult::Checked(plan.clone()))),
            Self::UpToDate => Some(Ok(CheckResult::Checked(no_update_plan(current)))),
            Self::Failed(class) => Some(Err((*class).into())),
            _ => None,
        }
    }
}

fn no_update_plan(current: &Version) -> UpdatePlan {
    UpdatePlan {
        current: current.clone(),
        latest: current.clone(),
        update_available: false,
        tag: String::new(),
        release_page: String::new(),
        asset: None,
        checksums_url: None,
    }
}

// ---------------------------------------------------------- shared state

#[derive(Debug)]
struct Shared {
    state: Mutex<SharedState>,
}

#[derive(Debug, Default)]
struct SharedState {
    /// Monotonically increasing token of the newest issued command. A worker
    /// result whose token is no longer current is dropped.
    token: u64,
    persisted: PersistedUpdateState,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, SharedState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn next_token(&self) -> u64 {
        let mut state = self.lock();
        state.token = state.token.wrapping_add(1);
        state.token
    }

    fn current_token(&self) -> u64 {
        self.lock().token
    }

    fn snapshot(&self) -> PersistedUpdateState {
        self.lock().persisted.clone()
    }

    fn ignored(&self) -> Vec<String> {
        // Do not inject snoozed versions into the check itself: the checker
        // would drop their release entirely and report UpToDate for a version
        // the host is only hiding for a while. Snoozing is applied to the
        // result below, so a newer version is still detected and offered.
        self.lock().persisted.ignored_versions.clone()
    }

    /// A version the host chose to ignore or snooze is still checked, but its
    /// offer is suppressed. This keeps newer versions visible to the checker.
    fn suppressed(&self, version: &str, now: u64) -> bool {
        let state = self.lock();
        state
            .persisted
            .ignored_versions
            .iter()
            .any(|ignored| canonical_version(ignored) == version)
            || (snooze_active(&state.persisted, now)
                && state
                    .persisted
                    .snoozed_version
                    .as_deref()
                    .is_some_and(|snoozed| canonical_version(snoozed) == version))
    }

    fn snooze_until_for(&self, version: &str, now: u64) -> Option<u64> {
        let state = self.lock();
        (snooze_active(&state.persisted, now)
            && state
                .persisted
                .snoozed_version
                .as_deref()
                .is_some_and(|snoozed| canonical_version(snoozed) == version))
        .then(|| state.persisted.snooze_until_unix_secs)
        .flatten()
    }
}

// ---------------------------------------------------------------- service

#[derive(Debug, Default)]
struct CancelFlag(AtomicBool);

impl CancelFlag {
    fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    fn clear(&self) {
        self.0.store(false, Ordering::SeqCst);
    }

    fn is_canceled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Owns the worker and the event receiver. `Drop` shuts the worker down.
pub struct UpdateService {
    commands: Option<SyncSender<Command>>,
    events: Receiver<Event>,
    worker: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
    cancel: Arc<CancelFlag>,
}

impl UpdateService {
    pub fn new(
        policy: UpdaterPolicy,
        persisted: PersistedUpdateState,
        checker: Arc<dyn ReleaseChecker>,
        downloader: Arc<dyn update_install::DownloadTransport + Send + Sync>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let (command_tx, command_rx) = sync_channel(COMMAND_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            state: Mutex::new(SharedState {
                token: 0,
                persisted,
            }),
        });
        let cancel = Arc::new(CancelFlag::default());
        let worker = Worker {
            policy,
            shared: Arc::clone(&shared),
            checker,
            downloader,
            clock,
            events: event_tx,
            plan: None,
            next_due: 0,
            cancel: Arc::clone(&cancel),
        };
        let thread = thread::Builder::new()
            .name("nova-updater".into())
            .spawn(move || run(worker, command_rx))
            .expect("spawn update worker");
        Self {
            commands: Some(command_tx),
            events: event_rx,
            worker: Some(thread),
            shared,
            cancel,
        }
    }

    /// Manual check: bypasses the throttle and backoff. Returns the token
    /// carried by its events.
    pub fn check_now(&self) -> Result<u64, CommandError> {
        let token = self.shared.next_token();
        self.cancel.cancel();
        self.try_send(Command::CheckNow { token })?;
        Ok(token)
    }

    /// Replace the host-supplied policy; the persisted snapshot is untouched.
    pub fn set_policy(&self, policy: UpdaterPolicy) -> Result<u64, CommandError> {
        let token = self.shared.next_token();
        self.cancel.cancel();
        self.try_send(Command::SetPolicy {
            token,
            policy: Box::new(policy),
        })?;
        Ok(token)
    }

    /// Download and verify the last offered update. An explicit download is the
    /// user confirmation required by `update_install::plan_update`; nothing is
    /// extracted, installed or launched.
    pub fn download(&self) -> Result<u64, CommandError> {
        let token = self.shared.next_token();
        self.cancel.clear();
        self.try_send(Command::Download { token })?;
        Ok(token)
    }

    /// Cancel an in-flight download. The flag is set before the command is
    /// queued, so the worker notices it between chunks without waiting.
    pub fn cancel(&self) -> Result<u64, CommandError> {
        let token = self.shared.next_token();
        self.cancel.cancel();
        self.try_send(Command::Cancel { token })?;
        Ok(token)
    }

    /// Push a fresh `UpdateNotifier::snapshot()` into the service.
    pub fn restore(&self, persisted: PersistedUpdateState) {
        self.shared.lock().persisted = persisted;
    }

    /// Secret-free persisted state, ready for `Settings::update_notifications`.
    pub fn snapshot(&self) -> PersistedUpdateState {
        self.shared.snapshot()
    }

    pub fn recv(&self) -> Result<Event, mpsc::RecvError> {
        self.events.recv()
    }

    pub fn try_recv(&self) -> Result<Event, mpsc::TryRecvError> {
        self.events.try_recv()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<Event, mpsc::RecvTimeoutError> {
        self.events.recv_timeout(timeout)
    }

    /// Drain currently queued events as host-facing transitions.
    pub fn drain(&self) -> Vec<Transition> {
        let mut out = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            out.push(event.transition());
        }
        out
    }

    fn try_send(&self, command: Command) -> Result<(), CommandError> {
        let sender = self.commands.as_ref().ok_or(CommandError::Shutdown)?;
        sender.try_send(command).map_err(|error| match error {
            TrySendError::Full(_) => CommandError::QueueFull,
            TrySendError::Disconnected(_) => CommandError::Shutdown,
        })
    }

    /// Stop accepting work and join the worker. Idempotent.
    pub fn shutdown(&mut self) {
        self.cancel.cancel();
        if let Some(sender) = self.commands.take() {
            let _ = sender.try_send(Command::Shutdown);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for UpdateService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ----------------------------------------------------------------- worker

struct Worker {
    policy: UpdaterPolicy,
    shared: Arc<Shared>,
    checker: Arc<dyn ReleaseChecker>,
    downloader: Arc<dyn update_install::DownloadTransport + Send + Sync>,
    clock: Arc<dyn Clock>,
    events: mpsc::Sender<Event>,
    plan: Option<UpdatePlan>,
    next_due: u64,
    cancel: Arc<CancelFlag>,
}

fn run(mut worker: Worker, commands: Receiver<Command>) {
    let now = worker.clock.unix_secs();
    let persisted = worker.shared.snapshot();
    worker.next_due = initial_due(&worker.policy, &persisted, now);
    loop {
        match commands.recv_timeout(POLL_INTERVAL) {
            Ok(Command::Shutdown) => break,
            Ok(Command::CheckNow { token }) => {
                if worker.is_current(token) {
                    worker.cancel.clear();
                    worker.check(token);
                }
            }
            Ok(Command::SetPolicy { token, policy }) => {
                if worker.is_current(token) {
                    worker.cancel.cancel();
                    worker.policy = *policy;
                    let now = worker.clock.unix_secs();
                    let persisted = worker.shared.snapshot();
                    worker.schedule(initial_due(&worker.policy, &persisted, now));
                }
            }
            Ok(Command::Download { token }) => {
                if worker.is_current(token) {
                    worker.download(token);
                }
            }
            Ok(Command::Cancel { token }) => {
                if worker.is_current(token) {
                    let now = worker.clock.unix_secs();
                    worker.schedule(now.saturating_add(worker.policy.check_interval.as_secs()));
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let now = worker.clock.unix_secs();
                if now >= worker.next_due {
                    let token = worker.shared.next_token();
                    worker.cancel.clear();
                    worker.check(token);
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

impl Worker {
    fn is_current(&self, token: u64) -> bool {
        self.shared.current_token() == token
    }

    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    fn schedule(&mut self, next_due: u64) {
        self.next_due = next_due;
        self.emit(Event::Idle { next_due });
    }

    fn fail(&mut self, class: FailureClass, token: u64) {
        let now = self.clock.unix_secs();
        let failures = {
            let mut state = self.shared.lock();
            if class != FailureClass::Canceled {
                state.persisted.consecutive_failures =
                    state.persisted.consecutive_failures.saturating_add(1);
                state.persisted.last_check_unix_secs = Some(now);
            }
            state.persisted.consecutive_failures
        };
        let delay = if class == FailureClass::Canceled {
            self.policy.check_interval
        } else {
            backoff(&self.policy, failures)
        };
        self.emit(Event::Failed { class, token });
        self.schedule(now.saturating_add(delay.as_secs()));
    }

    fn check(&mut self, token: u64) {
        self.emit(Event::Checking { token });
        let started = self.clock.unix_secs();
        let ignored = self.shared.ignored();
        let result = self.checker.check(
            &self.policy.current,
            self.policy.preference,
            &ignored,
            started,
        );
        if !self.is_current(token) {
            return;
        }
        let now = self.clock.unix_secs();
        match result {
            Ok(plan) => {
                {
                    let mut state = self.shared.lock();
                    state.persisted.last_check_unix_secs = Some(now);
                    state.persisted.consecutive_failures = 0;
                }
                let version = plan.latest.canonical();
                let suppressed = self.shared.suppressed(&version, now);
                if !plan.update_available || suppressed {
                    self.emit(Event::UpToDate { token });
                    let due = now.saturating_add(self.policy.check_interval.as_secs());
                    let due = self
                        .shared
                        .snooze_until_for(&version, now)
                        .map_or(due, |until| due.max(until));
                    self.schedule(due);
                } else {
                    self.plan = Some(plan.clone());
                    self.emit(Event::Available { plan, token });
                    self.schedule(now.saturating_add(self.policy.check_interval.as_secs()));
                }
            }
            Err(error) => self.fail(FailureClass::from(error), token),
        }
    }

    fn download(&mut self, token: u64) {
        self.cancel.clear();
        let Some(plan) = self.plan.clone() else {
            self.fail(FailureClass::Rejected, token);
            return;
        };
        let Some(checksums_url) = plan.checksums_url.clone() else {
            self.fail(FailureClass::Rejected, token);
            return;
        };
        // Checksums are bounded text; the exact length is not known up front.
        let request = FetchRequest {
            url: checksums_url,
            resume_from: 0,
            expected_len: MAX_CHECKSUM_BYTES,
        };
        let checksums = match self.downloader.fetch(&request) {
            Ok(response)
                if (200..300).contains(&response.status)
                    && response.body.len() as u64 <= MAX_CHECKSUM_BYTES =>
            {
                response.body
            }
            _ => {
                self.fail(FailureClass::Transport, token);
                return;
            }
        };
        if !self.is_current(token) || self.cancel.is_canceled() {
            self.fail(FailureClass::Canceled, token);
            return;
        }
        let checksums_text = String::from_utf8_lossy(&checksums);
        let install_policy = InstallPolicy {
            channel: self.policy.preference,
            ignored_versions: self.shared.ignored(),
            // Download is an explicit user action; there is no install effect.
            user_confirmed: true,
            launch_after_install: false,
        };
        let context = PlanContext {
            policy: &install_policy,
            environment: self.policy.environment,
            checksums_text: &checksums_text,
            archive_entries: &[],
            partial_bytes: None,
        };
        let prepared = match update_install::plan_update(&plan, &context) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.fail(from_install_error(error), token);
                return;
            }
        };
        let download = prepared.download.clone();
        let total = download.expected_size;
        if total > MAX_DOWNLOAD_BYTES {
            self.fail(FailureClass::Rejected, token);
            return;
        }
        let mut bytes = Vec::with_capacity(usize::try_from(total).unwrap_or(0));
        let mut received = download.resume_from;
        self.emit(Event::Progress {
            received,
            total,
            token,
        });
        while received < total {
            // Cancellation and superseding commands are observed between
            // chunks, never in the middle of a fetch. Cancellation wins over
            // staleness so the host always sees why a download stopped.
            if self.cancel.is_canceled() {
                self.fail(FailureClass::Canceled, token);
                return;
            }
            if !self.is_current(token) {
                return;
            }
            let len = self.policy.chunk_size.max(1).min(total - received);
            let request = FetchRequest {
                url: download.url.clone(),
                resume_from: received,
                expected_len: len,
            };
            let chunk = match update_install::fetch_bytes(
                self.downloader.as_ref(),
                &request,
                &mut DownloadControl::default(),
                &RetryPolicy::default(),
            ) {
                Ok(chunk) => chunk,
                Err(FetchError::Canceled) => {
                    self.fail(FailureClass::Canceled, token);
                    return;
                }
                Err(FetchError::Failed(error)) => {
                    self.fail(from_install_error(error), token);
                    return;
                }
            };
            if self.cancel.is_canceled() {
                self.fail(FailureClass::Canceled, token);
                return;
            }
            if !self.is_current(token) {
                return;
            }
            received = received.saturating_add(chunk.len() as u64);
            bytes.extend_from_slice(&chunk);
            self.emit(Event::Progress {
                received,
                total,
                token,
            });
        }
        if let Err(error) = update_install::verify_payload(&bytes, &download) {
            self.fail(from_install_error(error), token);
            return;
        }
        // The verified installer must reach disk: the host only receives a path.
        let path = match &self.policy.download_dir {
            Some(dir) => {
                let name = std::path::Path::new(&download.destination)
                    .file_name()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("update.exe"));
                let dir = dir.join(&prepared.version);
                if std::fs::create_dir_all(&dir).is_err()
                    || std::fs::write(dir.join(&name), &bytes).is_err()
                {
                    self.fail(FailureClass::Rejected, token);
                    return;
                }
                dir.join(name).to_string_lossy().into_owned()
            }
            None => download.destination,
        };
        self.emit(Event::Downloaded {
            path,
            version: prepared.version,
            token,
        });
        self.schedule(
            self.clock
                .unix_secs()
                .saturating_add(self.policy.check_interval.as_secs()),
        );
    }
}

fn canonical_version(input: &str) -> &str {
    input.trim().trim_start_matches(['v', 'V'])
}

fn snooze_active(persisted: &PersistedUpdateState, now: u64) -> bool {
    persisted.snoozed_version.is_some()
        && persisted
            .snooze_until_unix_secs
            .is_some_and(|until| now < until)
}

fn backoff(policy: &UpdaterPolicy, failures: u32) -> Duration {
    let exponent = failures.saturating_sub(1).min(32);
    let factor = 1_u64.checked_shl(exponent).unwrap_or(u64::MAX);
    Duration::from_secs(
        policy
            .backoff_base
            .as_secs()
            .saturating_mul(factor)
            .min(policy.backoff_max.as_secs()),
    )
}

fn initial_due(policy: &UpdaterPolicy, persisted: &PersistedUpdateState, now: u64) -> u64 {
    let mut due = now.saturating_add(policy.startup_delay.as_secs());
    if let Some(last) = persisted.last_check_unix_secs {
        due = due.max(last.saturating_add(policy.check_interval.as_secs()));
    }
    if persisted.consecutive_failures > 0 {
        due =
            due.max(now.saturating_add(backoff(policy, persisted.consecutive_failures).as_secs()));
    }
    due
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update_check::{AssetKind, PlannedAsset};
    use crate::update_notification::{
        Effect, NotificationPolicy, Timestamp, UpdateNotifier, UpdateState,
    };
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::sync::Condvar;
    use std::time::Instant;

    const NOW: u64 = 1_700_000_000;
    const NAME: &str = "NovaPlayer-0.3.0.zip";
    const HOST: &str = "https://github.com/mheci/nova-player/releases/download";

    #[derive(Default)]
    struct FakeClock {
        unix_secs: AtomicU64,
    }

    impl FakeClock {
        fn at(unix_secs: u64) -> Arc<Self> {
            Arc::new(Self {
                unix_secs: AtomicU64::new(unix_secs),
            })
        }
    }

    impl Clock for FakeClock {
        fn unix_secs(&self) -> u64 {
            self.unix_secs.load(Ordering::SeqCst)
        }
    }

    #[derive(Default)]
    struct Gate {
        released: Mutex<bool>,
        cond: Condvar,
    }

    impl Gate {
        fn wait(&self) {
            let mut released = self.released.lock().unwrap_or_else(|e| e.into_inner());
            while !*released {
                released = self.cond.wait(released).unwrap_or_else(|e| e.into_inner());
            }
        }

        fn release(&self) {
            *self.released.lock().unwrap_or_else(|e| e.into_inner()) = true;
            self.cond.notify_all();
        }
    }

    struct FakeChecker {
        results: Mutex<VecDeque<Result<UpdatePlan, UpdateError>>>,
        ignored: Mutex<Vec<Vec<String>>>,
        calls: AtomicUsize,
        gate: Option<Arc<Gate>>,
    }

    impl FakeChecker {
        fn new(results: Vec<Result<UpdatePlan, UpdateError>>) -> Arc<Self> {
            Arc::new(Self {
                results: Mutex::new(results.into()),
                ignored: Mutex::new(Vec::new()),
                calls: AtomicUsize::new(0),
                gate: None,
            })
        }

        fn gated(results: Vec<Result<UpdatePlan, UpdateError>>) -> (Arc<Self>, Arc<Gate>) {
            let gate = Arc::new(Gate::default());
            let checker = Self::new(results);
            // Safe: the struct is still owned solely by this function.
            let mut checker =
                Arc::try_unwrap(checker).unwrap_or_else(|_| unreachable!("fresh checker"));
            checker.gate = Some(Arc::clone(&gate));
            (Arc::new(checker), gate)
        }
    }

    impl ReleaseChecker for FakeChecker {
        fn check(
            &self,
            _current: &Version,
            _preference: ReleasePreference,
            ignored: &[String],
            now: u64,
        ) -> Result<UpdatePlan, UpdateError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            self.ignored
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(ignored.to_vec());
            if call == 0 {
                if let Some(gate) = &self.gate {
                    gate.wait();
                }
            }
            let _ = now;
            self.results
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front()
                .unwrap_or_else(|| Ok(no_update_plan(&Version::parse("0.2.0").unwrap())))
        }
    }

    struct FakeDownloader {
        bytes: Vec<u8>,
        checksums: Vec<u8>,
        gate: Option<Arc<Gate>>,
        calls: Mutex<Vec<FetchRequest>>,
    }

    impl FakeDownloader {
        fn new(bytes: &[u8], checksums: &str) -> Arc<Self> {
            Arc::new(Self {
                bytes: bytes.to_vec(),
                checksums: checksums.as_bytes().to_vec(),
                gate: None,
                calls: Mutex::new(Vec::new()),
            })
        }

        fn gated(bytes: &[u8], checksums: &str) -> (Arc<Self>, Arc<Gate>) {
            let gate = Arc::new(Gate::default());
            let downloader = Self::new(bytes, checksums);
            let mut downloader =
                Arc::try_unwrap(downloader).unwrap_or_else(|_| unreachable!("fresh downloader"));
            downloader.gate = Some(Arc::clone(&gate));
            (Arc::new(downloader), gate)
        }
    }

    impl update_install::DownloadTransport for FakeDownloader {
        fn fetch(&self, request: &FetchRequest) -> Result<update_install::FetchResponse, String> {
            self.calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(request.clone());
            let (body, status) = if request.url.contains("SHA256SUMS") {
                (self.checksums.clone(), 200)
            } else {
                if let Some(gate) = &self.gate {
                    gate.wait();
                }
                let start = request.resume_from as usize;
                if start > self.bytes.len() {
                    return Err("https://secret.invalid/token".into());
                }
                let end = (start + request.expected_len as usize).min(self.bytes.len());
                (self.bytes[start..end].to_vec(), 200)
            };
            Ok(update_install::FetchResponse { status, body })
        }
    }

    fn plan(bytes: &[u8]) -> UpdatePlan {
        UpdatePlan {
            current: Version::parse("0.2.0").unwrap(),
            latest: Version::parse("0.3.0").unwrap(),
            update_available: true,
            tag: "v0.3.0".into(),
            release_page: "https://github.com/mheci/nova-player/releases/tag/v0.3.0".into(),
            asset: Some(PlannedAsset {
                name: NAME.into(),
                url: format!("{HOST}/v0.3.0/{NAME}"),
                size: bytes.len() as u64,
                kind: AssetKind::PortableZip,
            }),
            checksums_url: Some(format!("{HOST}/v0.3.0/SHA256SUMS.txt")),
        }
    }

    fn sums(digest: &str) -> String {
        format!("{digest}  {NAME}\n")
    }

    fn no_update() -> Result<UpdatePlan, UpdateError> {
        Ok(no_update_plan(&Version::parse("0.2.0").unwrap()))
    }

    fn policy() -> UpdaterPolicy {
        UpdaterPolicy {
            current: Version::parse("0.2.0").unwrap(),
            startup_delay: Duration::ZERO,
            chunk_size: 100,
            ..UpdaterPolicy::default()
        }
    }

    fn start_service(
        checker: Arc<dyn ReleaseChecker>,
        downloader: Arc<dyn update_install::DownloadTransport + Send + Sync>,
        clock: Arc<dyn Clock>,
        persisted: PersistedUpdateState,
    ) -> UpdateService {
        UpdateService::new(policy(), persisted, checker, downloader, clock)
    }

    fn pump(service: &UpdateService, into: &mut Vec<Event>, timeout: Duration) -> bool {
        match service.recv_timeout(timeout) {
            Ok(event) => {
                into.push(event);
                true
            }
            Err(_) => false,
        }
    }

    /// Wait for an event matching `predicate`, discarding unrelated events.
    /// Use this when several checks share one stream: a count-based wait can
    /// observe stale events from a previous check.
    fn wait_for(
        service: &UpdateService,
        into: &mut Vec<Event>,
        predicate: impl Fn(&Event) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            match service.recv_timeout(Duration::from_millis(20)) {
                Ok(event) if predicate(&event) => {
                    into.push(event);
                    return;
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
        panic!("missing event in {into:?}");
    }

    /// Wait until the collected events satisfy a sequence predicate.
    fn wait_for_all(
        service: &UpdateService,
        into: &mut Vec<Event>,
        predicate: impl Fn(&[Event]) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !predicate(into) && Instant::now() < deadline {
            pump(service, into, Duration::from_millis(20));
        }
        assert!(predicate(into), "missing event in {into:?}");
    }

    fn has_idle(events: &[Event]) -> bool {
        events
            .last()
            .is_some_and(|event| matches!(event, Event::Idle { .. }))
    }

    #[test]
    fn check_emits_available_then_up_to_date() {
        let plan = plan(b"payload");
        let checker = FakeChecker::new(vec![Ok(plan.clone())]);
        let downloader =
            FakeDownloader::new(b"payload", &sums(&update_install::sha256_hex(b"payload")));
        let clock = FakeClock::at(NOW);
        let service = start_service(checker, downloader, clock, PersistedUpdateState::default());
        let mut events = Vec::new();
        wait_for_all(&service, &mut events, |e| {
            has_idle(e)
                && e.iter()
                    .any(|event| matches!(event, Event::Available { .. }))
        });
        assert!(matches!(events[0], Event::Checking { .. }));
        assert_eq!(
            events[1],
            Event::Available {
                plan: plan.clone(),
                token: 1
            }
        );
        assert!(matches!(
            events[2],
            Event::Idle {
                next_due: x
            } if x == NOW + update_check::CHECK_INTERVAL_SECS
        ));

        let token = service.check_now().unwrap();
        wait_for(&service, &mut events, |e| {
            matches!(e, Event::UpToDate { .. })
        });
        assert!(events.iter().any(|event| matches!(
            event,
            Event::UpToDate { token: t } if *t == token
        )));
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::Available { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn policy_throttle_and_startup_delay_math() {
        let recent = PersistedUpdateState {
            last_check_unix_secs: Some(NOW - 60),
            ..PersistedUpdateState::default()
        };
        let base = policy();
        assert_eq!(
            initial_due(&base, &recent, NOW),
            NOW - 60 + base.check_interval.as_secs()
        );

        let mut delayed = policy();
        delayed.startup_delay = Duration::from_secs(24 * 3_600);
        delayed.check_interval = Duration::from_secs(3_600);
        // The startup delay wins over the shorter interval from the stamp.
        assert_eq!(
            initial_due(&delayed, &recent, NOW + 3_600),
            NOW + 3_600 + 24 * 3_600
        );

        // An old check lets the interval govern instead of the startup delay.
        let old = PersistedUpdateState {
            last_check_unix_secs: Some(NOW - 2 * 24 * 3_600),
            ..PersistedUpdateState::default()
        };
        assert_eq!(initial_due(&delayed, &old, NOW), NOW + 24 * 3_600);
    }

    #[test]
    fn download_reports_progress_and_verifies_the_payload() {
        let bytes: Vec<u8> = (0..250).map(|i| (i % 251) as u8).collect();
        let digest = update_install::sha256_hex(&bytes);
        let plan = plan(&bytes);
        let checker = FakeChecker::new(vec![Ok(plan)]);
        let downloader = FakeDownloader::new(&bytes, &sums(&digest));
        let clock = FakeClock::at(NOW);
        let service = start_service(checker, downloader, clock, PersistedUpdateState::default());
        let mut events = Vec::new();
        wait_for(&service, &mut events, |e| {
            matches!(e, Event::Available { .. })
        });
        events.clear();

        let token = service.download().unwrap();
        wait_for_all(&service, &mut events, |e| {
            e.iter()
                .any(|event| matches!(event, Event::Downloaded { .. } | Event::Failed { .. }))
        });
        let progress: Vec<u64> = events
            .iter()
            .filter_map(|event| match event {
                Event::Progress {
                    received, token: t, ..
                } if *t == token => Some(*received),
                _ => None,
            })
            .collect();
        assert_eq!(progress, [0, 100, 200, 250]);
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Downloaded { path, version, token: t }
                if *t == token
                    && version == "0.3.0"
                    && *path == format!(r"%LOCALAPPDATA%\nova-player\updates\0.3.0\{NAME}")
        )));
        assert!(!events.iter().any(|e| matches!(e, Event::Failed { .. })));
    }

    #[test]
    fn verified_download_is_written_to_the_host_folder() {
        let bytes: Vec<u8> = (0..250).map(|i| (i % 251) as u8).collect();
        let digest = update_install::sha256_hex(&bytes);
        let plan = plan(&bytes);
        let checker = FakeChecker::new(vec![Ok(plan)]);
        let downloader = FakeDownloader::new(&bytes, &sums(&digest));
        let dir = std::env::temp_dir().join(format!("nova-update-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let service = UpdateService::new(
            UpdaterPolicy {
                download_dir: Some(dir.clone()),
                ..policy()
            },
            PersistedUpdateState::default(),
            checker,
            downloader,
            FakeClock::at(NOW),
        );
        let mut events = Vec::new();
        wait_for(&service, &mut events, |e| {
            matches!(e, Event::Available { .. })
        });
        events.clear();
        service.download().unwrap();
        wait_for_all(&service, &mut events, |e| {
            e.iter()
                .any(|event| matches!(event, Event::Downloaded { .. } | Event::Failed { .. }))
        });
        let downloaded = events
            .iter()
            .find_map(|event| match event {
                Event::Downloaded { path, .. } => Some(PathBuf::from(path)),
                _ => None,
            })
            .expect("a verified download must publish its path");
        assert!(downloaded.starts_with(&dir));
        assert_eq!(std::fs::read(&downloaded).unwrap(), bytes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hash_mismatch_fails_without_publishing_a_path() {
        let bytes: Vec<u8> = (0..150).map(|i| i as u8).collect();
        let plan = plan(&bytes);
        let checker = FakeChecker::new(vec![Ok(plan)]);
        let downloader = FakeDownloader::new(&bytes, &sums(&"f".repeat(64)));
        let service = start_service(
            checker,
            downloader,
            FakeClock::at(NOW),
            PersistedUpdateState::default(),
        );
        let mut events = Vec::new();
        wait_for(&service, &mut events, |e| {
            matches!(e, Event::Available { .. })
        });
        events.clear();
        let token = service.download().unwrap();
        wait_for(&service, &mut events, |e| matches!(e, Event::Failed { .. }));
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Failed { class: FailureClass::Verification, token: t } if *t == token
        )));
        assert!(!events.iter().any(|e| matches!(e, Event::Downloaded { .. })));
    }

    #[test]
    fn cancel_stops_between_chunks() {
        let bytes: Vec<u8> = vec![7; 250];
        let plan = plan(&bytes);
        let checker = FakeChecker::new(vec![Ok(plan)]);
        let (downloader, gate) =
            FakeDownloader::gated(&bytes, &sums(&update_install::sha256_hex(&bytes)));
        let service = start_service(
            checker,
            downloader,
            FakeClock::at(NOW),
            PersistedUpdateState::default(),
        );
        let mut events = Vec::new();
        wait_for(&service, &mut events, |e| {
            matches!(e, Event::Available { .. })
        });
        events.clear();

        let token = service.download().unwrap();
        wait_for(&service, &mut events, |e| {
            matches!(e, Event::Progress { .. })
        });
        service.cancel().unwrap();
        gate.release();
        wait_for(&service, &mut events, |e| matches!(e, Event::Failed { .. }));
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Failed { class: FailureClass::Canceled, token: t } if *t == token
        )));
        assert!(!events.iter().any(|e| matches!(e, Event::Downloaded { .. })));
    }

    #[test]
    fn failures_back_off_exponentially_and_are_secret_free() {
        let checker = FakeChecker::new(vec![Err(UpdateError::Http), Err(UpdateError::Http)]);
        let downloader = FakeDownloader::new(b"x", &sums(&update_install::sha256_hex(b"x")));
        let clock = FakeClock::at(NOW);
        let service = start_service(
            checker,
            downloader,
            clock.clone(),
            PersistedUpdateState::default(),
        );
        let mut events = Vec::new();
        wait_for_all(&service, &mut events, |e| {
            has_idle(e) && e.iter().any(|event| matches!(event, Event::Failed { .. }))
        });
        assert!(matches!(
            events.last(),
            Some(Event::Idle { next_due: x }) if *x == NOW + 60
        ));
        assert_eq!(service.snapshot().consecutive_failures, 1);
        events.clear();

        clock.unix_secs.store(NOW + 61, Ordering::SeqCst);
        wait_for_all(&service, &mut events, |e| {
            has_idle(e) && e.iter().any(|event| matches!(event, Event::Failed { .. }))
        });
        assert!(matches!(
            events.last(),
            Some(Event::Idle { next_due: x }) if *x == NOW + 61 + 120
        ));
        assert_eq!(service.snapshot().consecutive_failures, 2);
        for event in &events {
            let text = format!("{event:?}");
            assert!(!text.contains("https://"), "{event:?}");
            assert!(!text.contains("token="), "{event:?}");
        }
    }

    #[test]
    fn stale_check_and_download_tokens_are_dropped() {
        let bytes = vec![3_u8; 150];
        let plan = plan(&bytes);
        let (checker, gate) = FakeChecker::gated(vec![Ok(plan.clone()), no_update()]);
        let downloader = FakeDownloader::new(&bytes, &sums(&update_install::sha256_hex(&bytes)));
        let service = start_service(
            checker,
            downloader,
            FakeClock::at(NOW),
            PersistedUpdateState::default(),
        );
        let first = service.check_now().unwrap();
        let second = service.check_now().unwrap();
        assert_ne!(first, second);
        gate.release();
        let mut events = Vec::new();
        wait_for_all(&service, &mut events, has_idle);
        let checking: Vec<u64> = events
            .iter()
            .filter_map(|event| match event {
                Event::Checking { token } => Some(*token),
                _ => None,
            })
            .collect();
        assert_eq!(checking, [second]);
        assert!(!events.iter().any(|event| matches!(
            event,
            Event::Available { token, .. } if *token == first
        )));

        // Stale check: a new command supersedes the first check in flight.
        // The gate is released after both requests have been issued, so the
        // first result arrives late and must not produce events.
        let (checker2, gate2) = FakeChecker::gated(vec![Ok(plan.clone()), no_update()]);
        let downloader2 = FakeDownloader::new(&bytes, &sums(&update_install::sha256_hex(&bytes)));
        let service2 = start_service(
            checker2,
            downloader2,
            FakeClock::at(NOW),
            PersistedUpdateState::default(),
        );
        // The first automatic check is already blocked in the gate.
        let stale = service2.check_now().unwrap();
        // Release the first check, then immediately supersede it.
        gate2.release();
        let fresh = service2.check_now().unwrap();
        let mut events2 = Vec::new();
        wait_for_all(&service2, &mut events2, |e| {
            e.iter().any(|event| matches!(event, Event::Idle { .. }))
        });
        let checking: Vec<u64> = events2
            .iter()
            .filter_map(|event| match event {
                Event::Checking { token } => Some(*token),
                _ => None,
            })
            .collect();
        assert!(
            !checking.contains(&stale),
            "stale check was emitted: {events2:?}"
        );
        assert!(checking.contains(&fresh));
        assert!(!events2.iter().any(|event| matches!(
            event,
            Event::Available { token, .. } if *token == stale
        )));
    }

    #[test]
    fn ignored_and_snoozed_versions_stay_quiet() {
        let bytes = b"payload";
        let plan = plan(bytes);
        let checker = FakeChecker::new(vec![Ok(plan.clone()), Ok(plan.clone())]);
        let downloader = FakeDownloader::new(bytes, &sums(&update_install::sha256_hex(bytes)));
        let persisted = PersistedUpdateState {
            ignored_versions: vec!["v0.3.0".into()],
            ..PersistedUpdateState::default()
        };
        let service = start_service(checker, downloader, FakeClock::at(NOW), persisted);
        let mut events = Vec::new();
        wait_for_all(&service, &mut events, has_idle);
        // An ignored version still gets a check result, but is reported as
        // UpToDate instead of being offered again.
        assert!(events.iter().any(|e| matches!(e, Event::Checking { .. })));
        assert!(events.iter().any(|e| matches!(e, Event::UpToDate { .. })));
        assert!(!events.iter().any(|e| matches!(e, Event::Available { .. })));
        events.clear();

        let snoozed = PersistedUpdateState {
            snooze_until_unix_secs: Some(NOW + 600),
            snoozed_version: Some("0.3.0".into()),
            ..PersistedUpdateState::default()
        };
        service.restore(snoozed);
        service.check_now().unwrap();
        wait_for(&service, &mut events, |e| {
            matches!(e, Event::UpToDate { .. })
        });
        assert!(!events.iter().any(|e| matches!(e, Event::Available { .. })));
    }

    #[test]
    fn transitions_feed_a_caller_owned_notifier_and_persist_without_secrets() {
        let bytes = b"payload";
        let plan = plan(bytes);
        let checker = FakeChecker::new(vec![Ok(plan.clone()), Ok(plan.clone())]);
        let downloader = FakeDownloader::new(bytes, &sums(&update_install::sha256_hex(bytes)));
        let service = start_service(
            checker,
            downloader,
            FakeClock::at(NOW),
            PersistedUpdateState::default(),
        );
        let mut events = Vec::new();
        wait_for(&service, &mut events, |e| {
            matches!(e, Event::Available { .. })
        });
        // Drain the startup result before issuing the host's own check, so
        // only the fresh result is mapped to its notifier token.
        service.drain();

        let mut notifier = UpdateNotifier::new(NotificationPolicy::default());
        let stamp = Timestamp::new(Instant::now(), NOW);
        let notifier_token = match notifier.check_now(stamp).unwrap() {
            Effect::CheckRequested { token, .. } => token,
            other => panic!("unexpected {other:?}"),
        };
        service.check_now().unwrap();
        let second = {
            let mut fresh = Vec::new();
            wait_for(&service, &mut fresh, |e| {
                matches!(e, Event::Available { .. })
            });
            fresh.pop().unwrap()
        };
        let current = Version::parse("0.2.0").unwrap();
        // Feed the second check result directly; drain() below covers the
        // transition mapping without racing the worker's event stream.
        if let Some(result) = second.transition().check_result(&current) {
            notifier.finish_check(stamp, notifier_token, result);
        }
        for transition in service.drain() {
            if let Some(result) = transition.check_result(&current) {
                notifier.finish_check(stamp, notifier_token, result);
            }
        }
        assert_eq!(
            notifier.state(),
            &UpdateState::Available { plan: plan.clone() }
        );
        let snapshot = notifier.snapshot();
        service.restore(snapshot.clone());
        assert_eq!(service.snapshot(), snapshot);
        let json = serde_json::to_string(&snapshot).unwrap();
        for secret in ["http", "token", "secret", "github"] {
            assert!(
                !json.contains(secret),
                "persisted state leaked {secret}: {json}"
            );
        }
    }

    #[test]
    fn shutdown_is_idempotent_and_stops_accepting_commands() {
        let checker = FakeChecker::new(vec![no_update()]);
        let downloader = FakeDownloader::new(b"x", &sums(&update_install::sha256_hex(b"x")));
        let mut service = start_service(
            checker,
            downloader,
            FakeClock::at(NOW),
            PersistedUpdateState::default(),
        );
        service.shutdown();
        assert_eq!(service.check_now(), Err(CommandError::Shutdown));
        assert_eq!(service.download(), Err(CommandError::Shutdown));
        assert_eq!(service.set_policy(policy()), Err(CommandError::Shutdown));
        service.shutdown();
    }
}

//! UI-free library scan scheduler.
//!
//! Decides *when* a library root should be scanned. It never walks a folder,
//! writes to SQLite, spawns a thread or reads a clock on its own: every method
//! that needs time takes an injected `Instant`, so the host owns time and tests
//! can drive a virtual clock. The host executes a [`Event::Due`] through the
//! [`crate::library_worker`] and reports the outcome back with the generation
//! carried by the event; results from an older generation are ignored.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::library_sources::SourceDiff;
use crate::library_worker::ScanStats;
use crate::player::path_key;

const HOUR: Duration = Duration::from_secs(3_600);
const MAX_FAILURES: u32 = 32;

/// Tunable scan policies. `interval_hours` drives routine rescans; the other
/// limits bound the queue, the rolling hourly budget and failure backoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedulerConfig {
    pub interval_hours: u64,
    pub max_pending: usize,
    pub max_scans_per_hour: usize,
    pub backoff_base: Duration,
    pub backoff_max: Duration,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            interval_hours: 6,
            max_pending: 16,
            max_scans_per_hour: 60,
            backoff_base: Duration::from_secs(60),
            backoff_max: HOUR,
        }
    }
}

/// Why a scan was requested. The variant also decides queue priority: manual
/// requests overtake all scheduled work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanReason {
    Startup,
    Manual,
    Interval,
    Watched,
    SourceChanged,
}

impl ScanReason {
    fn priority(self) -> u8 {
        match self {
            Self::Manual => 0,
            Self::SourceChanged => 1,
            Self::Watched => 2,
            Self::Startup => 3,
            Self::Interval => 4,
        }
    }
}

/// One scheduler output. `generation` correlates a host scan with its result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Due {
        root: PathBuf,
        reason: ScanReason,
        generation: u64,
    },
    Started {
        root: PathBuf,
        generation: u64,
    },
    Finished {
        root: PathBuf,
        generation: u64,
        stats: ScanStats,
    },
    Failed {
        root: PathBuf,
        generation: u64,
        message: String,
    },
    Cancelled {
        root: PathBuf,
        generation: u64,
    },
    Idle {
        /// Earliest next deadline, clamped to `now`; `None` when nothing is armed.
        next_due: Option<Instant>,
    },
}

/// A root handed to the scheduler. `watched` opts into mtime-triggered scans;
/// `enabled = false` sources never scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSpec {
    pub path: PathBuf,
    pub enabled: bool,
    pub watched: bool,
}

impl SourceSpec {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            enabled: true,
            watched: false,
        }
    }
}

#[derive(Debug, Clone)]
struct RootState {
    path: PathBuf,
    enabled: bool,
    watched: bool,
    source_id: Option<i64>,
    /// Last observed mtime; `None` means the folder is missing and is skipped.
    last_mtime: Option<SystemTime>,
    missing: bool,
    last_scan: Option<Instant>,
    failures: u32,
    retry_at: Option<Instant>,
    generation: u64,
}

impl RootState {
    fn new(path: PathBuf, enabled: bool, watched: bool, source_id: Option<i64>) -> Self {
        Self {
            path,
            enabled,
            watched,
            source_id,
            last_mtime: None,
            missing: false,
            last_scan: None,
            failures: 0,
            retry_at: None,
            generation: 0,
        }
    }
}

#[derive(Debug, Clone)]
struct Pending {
    key: String,
    reason: ScanReason,
    seq: u64,
}

#[derive(Debug, Clone)]
struct InFlight {
    key: String,
    generation: u64,
}

/// Pure scheduling state machine. At most one scan is in flight at a time,
/// matching the single-owner database worker.
#[derive(Debug)]
pub struct ScanScheduler {
    config: SchedulerConfig,
    roots: BTreeMap<String, RootState>,
    pending: Vec<Pending>,
    in_flight: Option<InFlight>,
    /// Starts of scans issued in the rolling hourly budget window.
    issued: VecDeque<Instant>,
    seq: u64,
    shutdown: bool,
}

impl ScanScheduler {
    pub fn new(config: SchedulerConfig) -> Self {
        let config = SchedulerConfig {
            max_pending: config.max_pending.max(1),
            max_scans_per_hour: config.max_scans_per_hour.max(1),
            ..config
        };
        Self {
            config,
            roots: BTreeMap::new(),
            pending: Vec::new(),
            in_flight: None,
            issued: VecDeque::new(),
            seq: 0,
            shutdown: false,
        }
    }

    /// Register a source and queue its startup scan. Returns false when the
    /// scheduler is shut down, the root is already known or the queue is full.
    pub fn add_source(&mut self, spec: SourceSpec) -> bool {
        if self.shutdown {
            return false;
        }
        let key = path_key(&spec.path);
        if self.roots.contains_key(&key) {
            return false;
        }
        self.roots.insert(
            key.clone(),
            RootState::new(spec.path, spec.enabled, spec.watched, None),
        );
        if spec.enabled {
            self.queue(&key, ScanReason::Startup)
        } else {
            true
        }
    }

    /// Explicit rescan request. Coalesces with anything already pending for the
    /// root and outranks scheduled work.
    pub fn request_manual(&mut self, root: &Path) -> bool {
        if self.shutdown {
            return false;
        }
        let key = path_key(root);
        let eligible = self
            .roots
            .get(&key)
            .is_some_and(|state| state.enabled && !state.missing);
        eligible && self.queue(&key, ScanReason::Manual)
    }

    /// Enable or disable a root. Disabling drops its queued work and cancels an
    /// in-flight scan; re-enabling queues a source-change rescan.
    pub fn set_enabled(&mut self, root: &Path, enabled: bool) -> Vec<Event> {
        let key = path_key(root);
        let Some(state) = self.roots.get_mut(&key) else {
            return Vec::new();
        };
        if state.enabled == enabled {
            return Vec::new();
        }
        state.enabled = enabled;
        let was_missing = state.missing;
        if !enabled {
            state.retry_at = None;
        }
        let mut events = Vec::new();
        if !enabled {
            self.pending.retain(|pending| pending.key != key);
            events.extend(self.cancel_key(&key));
        } else if !was_missing {
            self.queue(&key, ScanReason::SourceChanged);
        }
        events
    }

    /// Supply the current mtime of a watched root. `None` marks it missing and
    /// suspends its scans. A changed mtime triggers a watched rescan; a folder
    /// returning from missing triggers a source-change rescan.
    pub fn observe(&mut self, root: &Path, mtime: Option<SystemTime>) -> Vec<Event> {
        let key = path_key(root);
        let Some(state) = self.roots.get_mut(&key) else {
            return Vec::new();
        };
        let previous = state.last_mtime;
        let was_missing = state.missing;
        let watched = state.watched;
        state.last_mtime = mtime;
        state.missing = mtime.is_none();
        if state.missing {
            state.retry_at = None;
        }
        let trigger = if was_missing && mtime.is_some() {
            Some(ScanReason::SourceChanged)
        } else if watched && previous.is_some() && previous != mtime {
            Some(ScanReason::Watched)
        } else {
            None
        };

        let mut events = Vec::new();
        if state.missing {
            self.pending.retain(|pending| pending.key != key);
            events.extend(self.cancel_key(&key));
        } else if let Some(reason) = trigger {
            self.queue(&key, reason);
        }
        events
    }

    /// Apply a `library_sources` snapshot diff: changed sources are rescanned,
    /// stopped sources are removed together with their queued/in-flight work.
    pub fn apply_source_diff(&mut self, diff: &SourceDiff) -> Vec<Event> {
        let mut events = Vec::new();
        for entry in &diff.rescan {
            let key = path_key(&entry.path);
            match self.roots.get_mut(&key) {
                Some(state) => {
                    state.source_id = Some(entry.id);
                    state.enabled = entry.enabled;
                    state.missing = false;
                    state.retry_at = None;
                }
                None => {
                    self.roots.insert(
                        key.clone(),
                        RootState::new(entry.path.clone(), entry.enabled, false, Some(entry.id)),
                    );
                }
            }
            if entry.enabled {
                self.queue(&key, ScanReason::SourceChanged);
            } else {
                self.pending.retain(|pending| pending.key != key);
                events.extend(self.cancel_key(&key));
            }
        }

        for id in &diff.stop {
            let keys: Vec<String> = self
                .roots
                .iter()
                .filter(|(_, state)| state.source_id == Some(*id))
                .map(|(key, _)| key.clone())
                .collect();
            for key in keys {
                events.extend(self.cancel_key(&key));
                self.pending.retain(|pending| pending.key != key);
                self.roots.remove(&key);
            }
        }
        events
    }

    /// Issue the highest-priority runnable request as a [`Event::Due`], then
    /// emit [`Event::Idle`] with the next deadline. Only one scan runs at a
    /// time; re-armed interval and backoff deadlines are picked up here. The
    /// host should call this on startup and on every wake-up.
    pub fn tick(&mut self, now: Instant) -> Vec<Event> {
        let mut events = Vec::new();
        if self.shutdown {
            events.push(Event::Idle { next_due: None });
            return events;
        }
        self.prune_issued(now);
        let roots = &self.roots;
        self.pending.retain(|pending| {
            roots
                .get(&pending.key)
                .is_some_and(|s| s.enabled && !s.missing)
        });

        let interval = self.interval();
        let armable: Vec<String> = self
            .roots
            .iter()
            .filter(|(key, _)| {
                self.eligible(key)
                    && !self.pending.iter().any(|pending| &pending.key == *key)
                    && self
                        .in_flight
                        .as_ref()
                        .is_none_or(|flight| flight.key != **key)
            })
            .filter_map(|(key, state)| {
                if let Some(at) = state.retry_at {
                    return (at <= now).then(|| key.clone());
                }
                state
                    .last_scan
                    .and_then(|last| (last + interval <= now).then(|| key.clone()))
            })
            .collect();
        for key in armable {
            if let Some(state) = self.roots.get_mut(&key) {
                state.retry_at = None;
            }
            self.queue(&key, ScanReason::Interval);
        }

        while self.in_flight.is_none() {
            let candidate = self
                .pending
                .iter()
                .enumerate()
                .filter(|(_, pending)| self.ready(&pending.key, now))
                .min_by_key(|(_, pending)| (pending.reason.priority(), pending.seq))
                .map(|(index, _)| index);
            let Some(index) = candidate else { break };
            if self.issued.len() >= self.config.max_scans_per_hour {
                break;
            }
            let pending = self.pending.remove(index);
            let Some(state) = self.roots.get_mut(&pending.key) else {
                continue;
            };
            state.generation = state.generation.saturating_add(1);
            let generation = state.generation;
            let root = state.path.clone();
            self.in_flight = Some(InFlight {
                key: pending.key,
                generation,
            });
            self.issued.push_back(now);
            events.push(Event::Due {
                root,
                reason: pending.reason,
                generation,
            });
        }

        events.push(Event::Idle {
            next_due: self.next_due(now),
        });
        events
    }

    /// Earliest armed deadline, never in the past. `None` means no enabled,
    /// present source has an interval or retry armed.
    pub fn next_due(&self, now: Instant) -> Option<Instant> {
        let interval = self.interval();
        let mut due: Option<Instant> = None;
        for state in self.roots.values() {
            if !state.enabled || state.missing {
                continue;
            }
            let deadline = state
                .retry_at
                .or_else(|| state.last_scan.map(|last| last + interval));
            if let Some(deadline) = deadline {
                due = Some(due.map_or(deadline, |current| current.min(deadline)));
            }
        }
        // When the hourly budget is the only blocker, its window expiry is the
        // next moment work can run.
        if self.in_flight.is_none()
            && self.issued.len() >= self.config.max_scans_per_hour
            && self
                .pending
                .iter()
                .any(|pending| self.eligible(&pending.key))
        {
            if let Some(oldest) = self.issued.front() {
                due = Some(due.map_or(*oldest + HOUR, |current| current.min(*oldest + HOUR)));
            }
        }
        due.map(|deadline| deadline.max(now))
    }

    pub fn is_idle(&self) -> bool {
        self.in_flight.is_none() && self.pending.is_empty()
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Confirm a `Due` was picked up. Stale generations produce no event.
    pub fn started(&self, root: &Path, generation: u64) -> Vec<Event> {
        if !self.is_current(root, generation) {
            return Vec::new();
        }
        vec![Event::Started {
            root: root.to_path_buf(),
            generation,
        }]
    }

    /// Complete a scan: clears backoff and starts the next interval window.
    /// A stale generation changes nothing.
    pub fn finished(
        &mut self,
        root: &Path,
        generation: u64,
        stats: ScanStats,
        now: Instant,
    ) -> Vec<Event> {
        if !self.is_current(root, generation) {
            return Vec::new();
        }
        self.in_flight = None;
        if let Some(state) = self.roots.get_mut(&path_key(root)) {
            state.last_scan = Some(now);
            state.failures = 0;
            state.retry_at = None;
        }
        vec![Event::Finished {
            root: root.to_path_buf(),
            generation,
            stats,
        }]
    }

    /// Fail a scan and arm exponential backoff for the root.
    pub fn failed(
        &mut self,
        root: &Path,
        generation: u64,
        message: impl Into<String>,
        now: Instant,
    ) -> Vec<Event> {
        if !self.is_current(root, generation) {
            return Vec::new();
        }
        self.in_flight = None;
        let key = path_key(root);
        let failures = self.roots.get(&key).map_or(1, |state| {
            state.failures.saturating_add(1).min(MAX_FAILURES)
        });
        let delay = self.backoff(failures);
        if let Some(state) = self.roots.get_mut(&key) {
            state.failures = failures;
            state.retry_at = Some(now + delay);
        }
        vec![Event::Failed {
            root: root.to_path_buf(),
            generation,
            message: message.into(),
        }]
    }

    /// Host callback for a scan it cancelled itself.
    pub fn cancelled(&mut self, root: &Path, generation: u64) -> Vec<Event> {
        if !self.is_current(root, generation) {
            return Vec::new();
        }
        self.in_flight = None;
        vec![Event::Cancelled {
            root: root.to_path_buf(),
            generation,
        }]
    }

    /// Request cancellation of whatever is running or queued for `root`.
    pub fn cancel(&mut self, root: &Path) -> Vec<Event> {
        let key = path_key(root);
        let events = self.cancel_key(&key);
        self.pending.retain(|pending| pending.key != key);
        events
    }

    /// Cancel all work.
    pub fn cancel_all(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        if let Some(flight) = self.in_flight.take() {
            let root = self
                .roots
                .get(&flight.key)
                .map(|state| state.path.clone())
                .unwrap_or_default();
            events.push(Event::Cancelled {
                root,
                generation: flight.generation,
            });
        }
        self.pending.clear();
        events
    }

    /// Permanently stop scheduling and cancel outstanding work.
    pub fn shutdown(&mut self) -> Vec<Event> {
        self.shutdown = true;
        let mut events = self.cancel_all();
        events.push(Event::Idle { next_due: None });
        events
    }

    fn is_current(&self, root: &Path, generation: u64) -> bool {
        let key = path_key(root);
        self.in_flight
            .as_ref()
            .is_some_and(|flight| flight.key == key && flight.generation == generation)
    }

    fn cancel_key(&mut self, key: &str) -> Vec<Event> {
        let Some(flight) = self.in_flight.take_if(|flight| flight.key == key) else {
            return Vec::new();
        };
        let root = self
            .roots
            .get(key)
            .map(|state| state.path.clone())
            .unwrap_or_default();
        vec![Event::Cancelled {
            root,
            generation: flight.generation,
        }]
    }

    fn eligible(&self, key: &str) -> bool {
        self.roots
            .get(key)
            .is_some_and(|state| state.enabled && !state.missing)
    }

    /// Explicit and interval requests are not gated by the last scan; only a
    /// failure backoff defers a queued scan.
    fn ready(&self, key: &str, now: Instant) -> bool {
        self.roots
            .get(key)
            .is_some_and(|state| state.retry_at.is_none_or(|at| at <= now))
    }

    fn queue(&mut self, key: &str, reason: ScanReason) -> bool {
        if self.shutdown || !self.eligible(key) {
            return false;
        }
        if let Some(pending) = self.pending.iter_mut().find(|pending| pending.key == key) {
            if reason.priority() < pending.reason.priority() {
                pending.reason = reason;
            }
            return true;
        }
        if self.pending.len() >= self.config.max_pending {
            if reason != ScanReason::Manual {
                return false;
            }
            let victim = self
                .pending
                .iter()
                .enumerate()
                .filter(|(_, pending)| pending.reason != ScanReason::Manual)
                .max_by_key(|(_, pending)| pending.reason.priority())
                .map(|(index, _)| index);
            let Some(victim) = victim else { return false };
            self.pending.remove(victim);
        }
        let seq = self.seq;
        self.seq = self.seq.saturating_add(1);
        self.pending.push(Pending {
            key: key.to_owned(),
            reason,
            seq,
        });
        true
    }

    fn prune_issued(&mut self, now: Instant) {
        while self
            .issued
            .front()
            .and_then(|issued| now.checked_duration_since(*issued))
            .is_some_and(|age| age >= HOUR)
        {
            self.issued.pop_front();
        }
    }

    fn interval(&self) -> Duration {
        Duration::from_secs(self.config.interval_hours.saturating_mul(3_600))
    }

    fn backoff(&self, failures: u32) -> Duration {
        let shift = failures.saturating_sub(1).min(31);
        self.config
            .backoff_base
            .saturating_mul(1u32 << shift)
            .min(self.config.backoff_max)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;
    use crate::library_sources::{ScanMode, SourceDraft, SourceList, SourceSnapshot};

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

    fn root(name: &str) -> PathBuf {
        PathBuf::from(format!(r"C:\Media\{name}"))
    }

    fn dues(events: &[Event]) -> Vec<(PathBuf, ScanReason, u64)> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::Due {
                    root,
                    reason,
                    generation,
                } => Some((root.clone(), *reason, *generation)),
                _ => None,
            })
            .collect()
    }

    fn is_current(event: &Event, root: &Path, generation: u64) -> bool {
        match event {
            Event::Started {
                root: r,
                generation: g,
            }
            | Event::Finished {
                root: r,
                generation: g,
                ..
            }
            | Event::Failed {
                root: r,
                generation: g,
                ..
            }
            | Event::Cancelled {
                root: r,
                generation: g,
            } => r == root && *g == generation,
            _ => false,
        }
    }

    fn add(scheduler: &mut ScanScheduler, name: &str) -> PathBuf {
        let path = root(name);
        assert!(scheduler.add_source(SourceSpec::new(path.clone())));
        path
    }

    fn finish(scheduler: &mut ScanScheduler, root: &Path, generation: u64, now: Instant) {
        let events = scheduler.finished(root, generation, ScanStats::default(), now);
        assert!(events
            .iter()
            .any(|event| is_current(event, root, generation)));
    }

    fn draft(name: &str) -> SourceDraft {
        SourceDraft {
            path: root(name),
            name: name.to_owned(),
            ..SourceDraft::default()
        }
    }

    #[test]
    fn startup_scans_are_due_in_source_order_then_idle() {
        let clock = VirtualClock::new();
        let mut scheduler = ScanScheduler::new(SchedulerConfig::default());
        let a = add(&mut scheduler, "A");
        let b = add(&mut scheduler, "B");

        let events = scheduler.tick(clock.now());
        assert_eq!(dues(&events), vec![(a.clone(), ScanReason::Startup, 1)]);
        assert_eq!(events.last(), Some(&Event::Idle { next_due: None }));
        finish(&mut scheduler, &a, 1, clock.now());
        let events = scheduler.tick(clock.now());
        assert_eq!(dues(&events), vec![(b, ScanReason::Startup, 1)]);
    }

    #[test]
    fn manual_requests_are_prioritized_over_scheduled_work() {
        let clock = VirtualClock::new();
        let mut scheduler = ScanScheduler::new(SchedulerConfig::default());
        let a = add(&mut scheduler, "A");
        add(&mut scheduler, "B");
        let events = scheduler.tick(clock.now());
        let a_generation = dues(&events)[0].2;
        finish(&mut scheduler, &a, a_generation, clock.now());
        assert!(scheduler.request_manual(&a));

        let events = scheduler.tick(clock.now());
        assert_eq!(dues(&events), vec![(a, ScanReason::Manual, 2)]);
        assert_eq!(scheduler.pending_len(), 1, "B is still queued");
    }

    #[test]
    fn interval_rescan_fires_after_the_configured_hours() {
        let mut clock = VirtualClock::new();
        let config = SchedulerConfig {
            interval_hours: 1,
            ..SchedulerConfig::default()
        };
        let mut scheduler = ScanScheduler::new(config);
        let a = add(&mut scheduler, "A");
        let events = scheduler.tick(clock.now());
        let generation = dues(&events)[0].2;
        finish(&mut scheduler, &a, generation, clock.now());

        clock.advance(Duration::from_secs(3_599));
        assert!(dues(&scheduler.tick(clock.now())).is_empty());
        clock.advance(Duration::from_secs(1));
        assert_eq!(
            dues(&scheduler.tick(clock.now())),
            vec![(a, ScanReason::Interval, 2)]
        );
    }

    #[test]
    fn requests_coalesce_per_root_and_upgrade_to_manual() {
        let clock = VirtualClock::new();
        let mut scheduler = ScanScheduler::new(SchedulerConfig::default());
        let a = add(&mut scheduler, "A");
        let b = add(&mut scheduler, "B");
        let events = scheduler.tick(clock.now());
        let a_generation = dues(&events)[0].2;

        assert!(scheduler.request_manual(&a));
        assert!(
            scheduler.request_manual(&a),
            "duplicate request still accepted"
        );
        assert!(scheduler.request_manual(&b));
        assert_eq!(scheduler.pending_len(), 2, "one coalesced request per root");
        finish(&mut scheduler, &a, a_generation, clock.now());

        let events = scheduler.tick(clock.now());
        assert_eq!(dues(&events), vec![(b.clone(), ScanReason::Manual, 1)]);
        finish(&mut scheduler, &b, 1, clock.now());
        let events = scheduler.tick(clock.now());
        assert_eq!(dues(&events), vec![(a, ScanReason::Manual, 2)]);
    }

    #[test]
    fn only_one_scan_is_in_flight() {
        let clock = VirtualClock::new();
        let mut scheduler = ScanScheduler::new(SchedulerConfig::default());
        add(&mut scheduler, "A");
        add(&mut scheduler, "B");
        let events = scheduler.tick(clock.now());
        assert_eq!(dues(&events).len(), 1, "only one scan runs at a time");
        assert!(dues(&scheduler.tick(clock.now())).is_empty());
    }

    #[test]
    fn failures_back_off_exponentially() {
        let mut clock = VirtualClock::new();
        let config = SchedulerConfig {
            backoff_base: Duration::from_secs(60),
            backoff_max: Duration::from_secs(10 * 60),
            ..SchedulerConfig::default()
        };
        let mut scheduler = ScanScheduler::new(config);
        let a = add(&mut scheduler, "A");
        let events = scheduler.tick(clock.now());
        let first = dues(&events)[0].2;
        let failed = scheduler.failed(&a, first, "disk gone", clock.now());
        assert!(failed.iter().any(|event| is_current(event, &a, first)));

        assert!(dues(&scheduler.tick(clock.now())).is_empty());
        clock.advance(Duration::from_secs(60));
        assert_eq!(
            dues(&scheduler.tick(clock.now())),
            vec![(a.clone(), ScanReason::Interval, 2)]
        );
        let failed = scheduler.failed(&a, 2, "again", clock.now());
        assert!(failed
            .iter()
            .any(|event| matches!(event, Event::Failed { .. })));
        clock.advance(Duration::from_secs(60));
        assert!(dues(&scheduler.tick(clock.now())).is_empty());
        clock.advance(Duration::from_secs(60));
        assert_eq!(
            dues(&scheduler.tick(clock.now())),
            vec![(a, ScanReason::Interval, 3)]
        );
    }

    #[test]
    fn hourly_cap_defers_work_until_the_window_expires() {
        let mut clock = VirtualClock::new();
        let config = SchedulerConfig {
            max_scans_per_hour: 2,
            ..SchedulerConfig::default()
        };
        let mut scheduler = ScanScheduler::new(config);
        let a = add(&mut scheduler, "A");
        let b = add(&mut scheduler, "B");
        let c = add(&mut scheduler, "C");
        let events = scheduler.tick(clock.now());
        assert_eq!(dues(&events).len(), 1);
        finish(&mut scheduler, &a, 1, clock.now());
        let events = scheduler.tick(clock.now());
        assert_eq!(dues(&events).len(), 1);
        finish(&mut scheduler, &b, 1, clock.now());

        let events = scheduler.tick(clock.now());
        assert!(dues(&events).is_empty());
        assert_eq!(scheduler.pending_len(), 1);
        assert!(matches!(
            events.last(),
            Some(Event::Idle { next_due: Some(at) }) if *at == clock.now() + Duration::from_secs(3_600)
        ));
        clock.advance(Duration::from_secs(3_600));
        assert_eq!(
            dues(&scheduler.tick(clock.now())),
            vec![(c, ScanReason::Startup, 1)]
        );
    }

    #[test]
    fn disabled_and_missing_sources_are_skipped() {
        let clock = VirtualClock::new();
        let mut scheduler = ScanScheduler::new(SchedulerConfig::default());
        let a = add(&mut scheduler, "A");
        let b = add(&mut scheduler, "B");
        let events = scheduler.tick(clock.now());
        let a_generation = dues(&events)[0].2;

        let cancelled = scheduler.set_enabled(&a, false);
        assert!(cancelled
            .iter()
            .any(|event| is_current(event, &a, a_generation)));
        let events = scheduler.tick(clock.now());
        assert_eq!(dues(&events), vec![(b.clone(), ScanReason::Startup, 1)]);

        let cancelled = scheduler.observe(&b, None);
        assert!(cancelled
            .iter()
            .any(|event| matches!(event, Event::Cancelled { .. })));
        let events = scheduler.tick(clock.now());
        assert!(dues(&events).is_empty());
        assert!(matches!(
            events.last(),
            Some(Event::Idle { next_due: None })
        ));
    }

    #[test]
    fn watched_folder_mtime_change_triggers_a_scan() {
        let clock = VirtualClock::new();
        let mut scheduler = ScanScheduler::new(SchedulerConfig::default());
        let a = root("A");
        let spec = SourceSpec {
            watched: true,
            ..SourceSpec::new(a.clone())
        };
        assert!(scheduler.add_source(spec));
        let events = scheduler.tick(clock.now());
        finish(&mut scheduler, &a, dues(&events)[0].2, clock.now());

        let first = UNIX_EPOCH + Duration::from_secs(10);
        assert!(scheduler.observe(&a, Some(first)).is_empty());
        assert!(dues(&scheduler.tick(clock.now())).is_empty());

        let second = UNIX_EPOCH + Duration::from_secs(11);
        assert!(scheduler.observe(&a, Some(second)).is_empty());
        assert_eq!(
            dues(&scheduler.tick(clock.now())),
            vec![(a.clone(), ScanReason::Watched, 2)]
        );

        assert!(!scheduler.observe(&a, None).is_empty());
        assert!(dues(&scheduler.tick(clock.now())).is_empty());
    }

    #[test]
    fn source_diff_rescans_changed_and_stops_disabled_roots() {
        let clock = VirtualClock::new();
        let mut list = SourceList::new();
        let id_a = list.add(draft("A")).unwrap();
        list.add(draft("B")).unwrap();
        let snapshot = SourceSnapshot::capture(&list);
        let mut scheduler = ScanScheduler::new(SchedulerConfig::default());
        let a = add(&mut scheduler, "A");
        add(&mut scheduler, "B");
        let events = scheduler.tick(clock.now());
        finish(&mut scheduler, &a, dues(&events)[0].2, clock.now());
        let events = scheduler.tick(clock.now());
        finish(&mut scheduler, &root("B"), dues(&events)[0].2, clock.now());

        list.edit(
            id_a,
            SourceDraft {
                mode: ScanMode::Folder,
                ..draft("A")
            },
        )
        .unwrap();
        let diff = snapshot.diff(&list);
        assert_eq!(diff.rescan.len(), 1);
        scheduler.apply_source_diff(&diff);
        assert_eq!(
            dues(&scheduler.tick(clock.now())),
            vec![(a.clone(), ScanReason::SourceChanged, 2)]
        );
        finish(&mut scheduler, &a, 2, clock.now());

        let snapshot = SourceSnapshot::capture(&list);
        list.set_enabled(id_a, false).unwrap();
        let diff = snapshot.diff(&list);
        assert_eq!(diff.stop, vec![id_a]);
        scheduler.apply_source_diff(&diff);
        assert!(dues(&scheduler.tick(clock.now())).is_empty());
        assert!(!scheduler.request_manual(&a), "stopped source is gone");
    }

    #[test]
    fn stale_generation_results_are_ignored() {
        let mut clock = VirtualClock::new();
        let config = SchedulerConfig {
            interval_hours: 1,
            ..SchedulerConfig::default()
        };
        let mut scheduler = ScanScheduler::new(config);
        let a = add(&mut scheduler, "A");
        let events = scheduler.tick(clock.now());
        let generation = dues(&events)[0].2;

        assert!(scheduler
            .finished(&a, generation + 1, ScanStats::default(), clock.now())
            .is_empty());
        assert!(scheduler
            .failed(&a, generation + 1, "stale", clock.now())
            .is_empty());
        assert!(scheduler.cancelled(&a, generation + 1).is_empty());
        assert!(scheduler.started(&a, generation + 1).is_empty());

        let done = scheduler.finished(&a, generation, ScanStats::default(), clock.now());
        assert!(done.iter().any(|event| is_current(event, &a, generation)));
        clock.advance(Duration::from_secs(3_600));
        let events = scheduler.tick(clock.now());
        let next = dues(&events)[0].2;
        assert!(scheduler
            .finished(&a, generation, ScanStats::default(), clock.now())
            .is_empty());
        assert!(
            scheduler
                .finished(&a, next, ScanStats::default(), clock.now())
                .len()
                == 1
        );
    }

    #[test]
    fn cancel_and_shutdown_stop_all_work() {
        let clock = VirtualClock::new();
        let mut scheduler = ScanScheduler::new(SchedulerConfig::default());
        let a = add(&mut scheduler, "A");
        add(&mut scheduler, "B");
        let events = scheduler.tick(clock.now());
        let generation = dues(&events)[0].2;

        let cancelled = scheduler.cancel(&a);
        assert!(cancelled
            .iter()
            .any(|event| is_current(event, &a, generation)));
        assert!(scheduler
            .finished(&a, generation, ScanStats::default(), clock.now())
            .is_empty());

        let events = scheduler.tick(clock.now());
        assert_eq!(dues(&events).len(), 1);
        let cancelled = scheduler.shutdown();
        assert!(cancelled
            .iter()
            .any(|event| matches!(event, Event::Cancelled { .. })));
        assert!(!scheduler.request_manual(&a));
        assert!(dues(&scheduler.tick(clock.now())).is_empty());
        assert!(scheduler.is_idle());
    }

    #[test]
    fn bounded_queue_drops_excess_requests() {
        let clock = VirtualClock::new();
        let config = SchedulerConfig {
            max_pending: 2,
            ..SchedulerConfig::default()
        };
        let mut scheduler = ScanScheduler::new(config);
        let a = add(&mut scheduler, "A");
        let events = scheduler.tick(clock.now());
        let generation = dues(&events)[0].2;
        add(&mut scheduler, "B");
        add(&mut scheduler, "C");
        assert!(
            !scheduler.add_source(SourceSpec::new(root("D"))),
            "queue is full"
        );
        assert_eq!(scheduler.pending_len(), 2);
        finish(&mut scheduler, &a, generation, clock.now());
        assert_eq!(dues(&scheduler.tick(clock.now())).len(), 1);
    }

    #[test]
    fn next_due_uses_the_earliest_interval_or_retry_deadline() {
        let mut clock = VirtualClock::new();
        let config = SchedulerConfig {
            interval_hours: 1,
            backoff_base: Duration::from_secs(300),
            ..SchedulerConfig::default()
        };
        let mut scheduler = ScanScheduler::new(config);
        let a = add(&mut scheduler, "A");
        let events = scheduler.tick(clock.now());
        finish(&mut scheduler, &a, dues(&events)[0].2, clock.now());
        assert_eq!(
            scheduler.next_due(clock.now()),
            Some(clock.now() + Duration::from_secs(3_600))
        );

        clock.advance(Duration::from_secs(3_600));
        let events = scheduler.tick(clock.now());
        let generation = dues(&events)[0].2;
        scheduler.failed(&a, generation, "oops", clock.now());
        assert_eq!(
            scheduler.next_due(clock.now()),
            Some(clock.now() + Duration::from_secs(300))
        );
        clock.advance(Duration::from_secs(600));
        assert_eq!(scheduler.next_due(clock.now()), Some(clock.now()));
    }
}

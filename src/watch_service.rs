//! UI-free library watch service.
//!
//! Coordinates [`crate::fs_watch::FsWatcher`] (debounced filesystem deltas) with
//! [`crate::scan_scheduler::ScanScheduler`] (when to scan). It never touches the
//! database or walks a library root itself: issued scans are handed to a
//! [`ScanRequestSink`], whose results are reported back as commands. Generation
//! numbers from the scheduler make late results harmless.
//!
//! Time is supplied by the host through [`Command::Tick`] and the result
//! commands, so the coordination core is pure and can be driven by a virtual
//! clock in tests. [`WatchService`] wraps that core in a thread with bounded
//! command and event queues, following the same shape as
//! [`crate::library_worker::LibraryWorker`].

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::fs_watch::{Event as FsWatchEvent, FsWatcher, WatchConfig};
use crate::library_sources::SourceDiff;
use crate::library_worker::ScanStats;
use crate::player::path_key;
use crate::scan_scheduler::{
    Event as SchedulerEvent, ScanReason, ScanScheduler, SchedulerConfig, SourceSpec,
};

const COMMAND_CAPACITY: usize = 16;
const EVENT_CAPACITY: usize = 256;

/// Configuration of one source as seen by the watch service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceConfig {
    pub id: i64,
    pub path: PathBuf,
    pub enabled: bool,
    pub watched: bool,
}

/// A scan handed to the host's real indexer. `directories` is the coalesced set
/// of changed folders under `root`; empty means the whole root (startup,
/// interval and source-change scans).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanRequest {
    pub root: PathBuf,
    pub directories: Vec<PathBuf>,
    pub generation: u64,
    pub reason: ScanReason,
}

/// The host-side owner of DB/filesystem scanning. The service only calls this
/// trait; all heavy work stays outside this module.
pub trait ScanRequestSink: Send + Sync {
    fn request_scan(&self, request: ScanRequest);
    fn cancel_scan(&self, root: &Path, generation: u64);
}

impl ScanRequestSink for Arc<dyn ScanRequestSink> {
    fn request_scan(&self, request: ScanRequest) {
        (**self).request_scan(request);
    }

    fn cancel_scan(&self, root: &Path, generation: u64) {
        (**self).cancel_scan(root, generation);
    }
}

/// Minimal seam over `FsWatcher` used by the coordination core.
pub trait WatchSource {
    fn set_roots(&mut self, roots: &[PathBuf]);
    fn poll(&mut self, now: Instant) -> Vec<FsWatchEvent>;
    fn root_error(&self, root: &Path) -> Option<String>;
}

impl WatchSource for FsWatcher {
    fn set_roots(&mut self, roots: &[PathBuf]) {
        FsWatcher::set_roots(self, roots);
    }

    fn poll(&mut self, now: Instant) -> Vec<FsWatchEvent> {
        FsWatcher::poll(self, now)
    }

    fn root_error(&self, root: &Path) -> Option<String> {
        FsWatcher::error(self, root).map(str::to_owned)
    }
}

/// Minimal seam over `ScanScheduler` used by the coordination core.
pub trait ScanSchedulerSource {
    fn add_source(&mut self, spec: SourceSpec) -> bool;
    fn apply_source_diff(&mut self, diff: &SourceDiff) -> Vec<SchedulerEvent>;
    fn request_rescan(&mut self, root: &Path) -> bool;
    fn tick(&mut self, now: Instant) -> Vec<SchedulerEvent>;
    fn observe(&mut self, root: &Path, mtime: Option<SystemTime>) -> Vec<SchedulerEvent>;
    fn started(&self, root: &Path, generation: u64) -> Vec<SchedulerEvent>;
    fn finished(
        &mut self,
        root: &Path,
        generation: u64,
        stats: ScanStats,
        now: Instant,
    ) -> Vec<SchedulerEvent>;
    fn failed(
        &mut self,
        root: &Path,
        generation: u64,
        message: &str,
        now: Instant,
    ) -> Vec<SchedulerEvent>;
    fn shutdown(&mut self) -> Vec<SchedulerEvent>;
}

impl ScanSchedulerSource for ScanScheduler {
    fn add_source(&mut self, spec: SourceSpec) -> bool {
        ScanScheduler::add_source(self, spec)
    }

    fn apply_source_diff(&mut self, diff: &SourceDiff) -> Vec<SchedulerEvent> {
        ScanScheduler::apply_source_diff(self, diff)
    }

    fn request_rescan(&mut self, root: &Path) -> bool {
        ScanScheduler::request_manual(self, root)
    }

    fn tick(&mut self, now: Instant) -> Vec<SchedulerEvent> {
        ScanScheduler::tick(self, now)
    }

    fn observe(&mut self, root: &Path, mtime: Option<SystemTime>) -> Vec<SchedulerEvent> {
        ScanScheduler::observe(self, root, mtime)
    }

    fn started(&self, root: &Path, generation: u64) -> Vec<SchedulerEvent> {
        ScanScheduler::started(self, root, generation)
    }

    fn finished(
        &mut self,
        root: &Path,
        generation: u64,
        stats: ScanStats,
        now: Instant,
    ) -> Vec<SchedulerEvent> {
        ScanScheduler::finished(self, root, generation, stats, now)
    }

    fn failed(
        &mut self,
        root: &Path,
        generation: u64,
        message: &str,
        now: Instant,
    ) -> Vec<SchedulerEvent> {
        ScanScheduler::failed(self, root, generation, message, now)
    }

    fn shutdown(&mut self) -> Vec<SchedulerEvent> {
        ScanScheduler::shutdown(self)
    }
}

/// Commands into the service. Result commands are emitted by the host after it
/// observes the sink's worker; a stale generation produces no output event.
#[derive(Debug)]
pub enum Command {
    SetSources(Vec<SourceConfig>),
    ApplySourceDiff(SourceDiff),
    Tick {
        now: Instant,
    },
    ScanStarted {
        root: PathBuf,
        generation: u64,
    },
    ScanFinished {
        root: PathBuf,
        generation: u64,
        stats: ScanStats,
        now: Instant,
    },
    ScanFailed {
        root: PathBuf,
        generation: u64,
        message: String,
        now: Instant,
    },
    Shutdown,
}

/// Events out of the service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    ScanQueued {
        root: PathBuf,
        reason: ScanReason,
        generation: u64,
        directories: Vec<PathBuf>,
    },
    ScanStarted {
        root: PathBuf,
        generation: u64,
    },
    ScanFinished {
        root: PathBuf,
        generation: u64,
        stats: ScanStats,
    },
    Error {
        root: PathBuf,
        message: String,
    },
    Idle {
        next_due: Option<Instant>,
    },
}

/// Pure coordination state machine. The host drives time through commands; the
/// sink is the only path to real scanning.
pub struct WatchCore<W: WatchSource, S: ScanSchedulerSource, K: ScanRequestSink> {
    watcher: W,
    scheduler: S,
    sink: K,
    sources: BTreeMap<i64, SourceConfig>,
    /// Pending changed directories per root, kept until that root's scan is issued.
    targets: BTreeMap<String, (PathBuf, BTreeSet<PathBuf>)>,
    /// Roots whose watcher is currently failing and whose scans are suspended.
    missing: BTreeSet<String>,
    shutdown: bool,
}

impl<W: WatchSource, S: ScanSchedulerSource, K: ScanRequestSink> WatchCore<W, S, K> {
    pub fn new(watcher: W, scheduler: S, sink: K) -> Self {
        Self {
            watcher,
            scheduler,
            sink,
            sources: BTreeMap::new(),
            targets: BTreeMap::new(),
            missing: BTreeSet::new(),
            shutdown: false,
        }
    }

    /// Apply one command and return everything the host should observe.
    pub fn handle(&mut self, command: Command) -> Vec<Event> {
        if self.shutdown && !matches!(&command, Command::Shutdown) {
            return Vec::new();
        }
        match command {
            Command::SetSources(configs) => self.set_sources(configs),
            Command::ApplySourceDiff(diff) => self.apply_source_diff(&diff),
            Command::Tick { now } => self.tick(now),
            Command::ScanStarted { root, generation } => {
                self.scheduler_events(self.scheduler.started(&root, generation))
            }
            Command::ScanFinished {
                root,
                generation,
                stats,
                now,
            } => {
                let events = self.scheduler.finished(&root, generation, stats, now);
                self.scheduler_events(events)
            }
            Command::ScanFailed {
                root,
                generation,
                message,
                now,
            } => {
                let events = self.scheduler.failed(&root, generation, &message, now);
                self.scheduler_events(events)
            }
            Command::Shutdown => self.shutdown(),
        }
    }

    fn set_sources(&mut self, configs: Vec<SourceConfig>) -> Vec<Event> {
        self.sources.clear();
        self.targets.clear();
        self.missing.clear();
        for config in configs {
            self.scheduler.add_source(SourceSpec {
                path: config.path.clone(),
                enabled: config.enabled,
                watched: config.watched,
            });
            self.sources.insert(config.id, config);
        }
        self.sync_watcher_roots();
        Vec::new()
    }

    fn apply_source_diff(&mut self, diff: &SourceDiff) -> Vec<Event> {
        for entry in &diff.rescan {
            // A source entering via a diff has no watch preference yet; hosts
            // that need it should send a full SetSources instead.
            let watched = self
                .sources
                .get(&entry.id)
                .is_some_and(|config| config.watched);
            self.sources.insert(
                entry.id,
                SourceConfig {
                    id: entry.id,
                    path: entry.path.clone(),
                    enabled: entry.enabled,
                    watched,
                },
            );
            self.targets.remove(&path_key(&entry.path));
            self.missing.remove(&path_key(&entry.path));
        }
        for id in &diff.stop {
            if let Some(config) = self.sources.remove(id) {
                self.targets.remove(&path_key(&config.path));
                self.missing.remove(&path_key(&config.path));
            }
        }
        self.sync_watcher_roots();
        let events = self.scheduler.apply_source_diff(diff);
        self.scheduler_events(events)
    }

    fn sync_watcher_roots(&mut self) {
        let mut roots: Vec<PathBuf> = self
            .sources
            .values()
            .filter(|config| config.enabled)
            .map(|config| config.path.clone())
            .collect();
        roots.sort_by_key(|path| path_key(path));
        self.watcher.set_roots(&roots);
    }

    fn tick(&mut self, now: Instant) -> Vec<Event> {
        let mut out = Vec::new();

        for event in self.watcher.poll(now) {
            match event {
                FsWatchEvent::Added { root, path, .. }
                | FsWatchEvent::Removed { root, path, .. }
                | FsWatchEvent::Changed { root, path, .. }
                | FsWatchEvent::RescanNeeded { root, path } => {
                    self.record_target(&root, path);
                    self.scheduler.request_rescan(&root);
                }
                FsWatchEvent::Error { root, message } => {
                    out.push(Event::Error { root, message });
                }
            }
        }

        let roots: Vec<PathBuf> = self
            .sources
            .values()
            .filter(|config| config.enabled)
            .map(|config| config.path.clone())
            .collect();
        for root in roots {
            let key = path_key(&root);
            let failing = self.watcher.root_error(&root).is_some();
            if failing && !self.missing.contains(&key) {
                self.missing.insert(key);
                let events = self.scheduler.observe(&root, None);
                out.extend(self.scheduler_events(events));
            } else if !failing && self.missing.remove(&key) {
                let events = self.scheduler.observe(&root, Some(UNIX_EPOCH));
                out.extend(self.scheduler_events(events));
            }
        }

        for event in self.scheduler.tick(now) {
            match event {
                SchedulerEvent::Due {
                    root,
                    reason,
                    generation,
                } => {
                    let directories: Vec<PathBuf> = self
                        .targets
                        .remove(&path_key(&root))
                        .map(|(_, dirs)| dirs.into_iter().collect())
                        .unwrap_or_default();
                    self.sink.request_scan(ScanRequest {
                        root: root.clone(),
                        directories: directories.clone(),
                        generation,
                        reason,
                    });
                    out.push(Event::ScanQueued {
                        root,
                        reason,
                        generation,
                        directories,
                    });
                }
                other => out.extend(self.scheduler_events(vec![other])),
            }
        }
        out
    }

    fn record_target(&mut self, root: &Path, path: PathBuf) {
        let dir = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(root)
            .to_path_buf();
        self.targets
            .entry(path_key(root))
            .or_insert_with(|| (root.to_path_buf(), BTreeSet::new()))
            .1
            .insert(dir);
    }

    fn scheduler_events(&mut self, events: Vec<SchedulerEvent>) -> Vec<Event> {
        let mut out = Vec::new();
        for event in events {
            match event {
                SchedulerEvent::Started { root, generation } => {
                    out.push(Event::ScanStarted { root, generation });
                }
                SchedulerEvent::Finished {
                    root,
                    generation,
                    stats,
                } => out.push(Event::ScanFinished {
                    root,
                    generation,
                    stats,
                }),
                SchedulerEvent::Failed { root, message, .. } => {
                    out.push(Event::Error { root, message })
                }
                SchedulerEvent::Cancelled { root, generation } => {
                    self.sink.cancel_scan(&root, generation);
                }
                SchedulerEvent::Idle { next_due } => out.push(Event::Idle { next_due }),
                // Issued only from `tick`, where it is turned into a sink request.
                SchedulerEvent::Due { .. } => {}
            }
        }
        out
    }

    fn shutdown(&mut self) -> Vec<Event> {
        if self.shutdown {
            return Vec::new();
        }
        self.shutdown = true;
        let events = self.scheduler.shutdown();
        self.scheduler_events(events)
    }
}

/// Trait object used by the worker thread so tests can inject a blocking core.
trait Core: Send {
    fn handle(&mut self, command: Command) -> Vec<Event>;
    fn shutdown(&mut self) -> Vec<Event>;
}

impl<W, S, K> Core for WatchCore<W, S, K>
where
    W: WatchSource + Send,
    S: ScanSchedulerSource + Send,
    K: ScanRequestSink + 'static,
{
    fn handle(&mut self, command: Command) -> Vec<Event> {
        WatchCore::handle(self, command)
    }

    fn shutdown(&mut self) -> Vec<Event> {
        WatchCore::shutdown(self)
    }
}

/// Owns the coordination worker. Dropping it requests shutdown and joins.
pub struct WatchService {
    commands: SyncSender<Command>,
    events: Receiver<Event>,
    join: Option<JoinHandle<()>>,
}

impl WatchService {
    /// Spawn with the real watcher and scheduler. The sink owns all DB/FS work.
    pub fn spawn(
        watch_config: WatchConfig,
        scheduler_config: SchedulerConfig,
        sink: Arc<dyn ScanRequestSink>,
    ) -> io::Result<Self> {
        let core = WatchCore::new(
            FsWatcher::new(watch_config),
            ScanScheduler::new(scheduler_config),
            sink,
        );
        Self::spawn_core(core)
    }

    fn spawn_core<C: Core + 'static>(core: C) -> io::Result<Self> {
        let (command_tx, command_rx) = sync_channel(COMMAND_CAPACITY);
        let (event_tx, event_rx) = sync_channel(EVENT_CAPACITY);
        let join = thread::Builder::new()
            .name("nova-watch-service".into())
            .spawn(move || run(Box::new(core), command_rx, event_tx))?;
        Ok(Self {
            commands: command_tx,
            events: event_rx,
            join: Some(join),
        })
    }

    /// Non-blocking, so a full queue never freezes a UI thread.
    pub fn send(&self, command: Command) -> Result<(), TrySendError<Command>> {
        self.commands.try_send(command)
    }

    pub fn events(&self) -> &Receiver<Event> {
        &self.events
    }

    pub fn try_recv(&self) -> Result<Event, TryRecvError> {
        self.events.try_recv()
    }

    /// Shutdown gets through even when the command queue is full.
    pub fn shutdown(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for WatchService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run(mut core: Box<dyn Core>, commands: Receiver<Command>, events: SyncSender<Event>) {
    for command in commands {
        let out = if matches!(&command, Command::Shutdown) {
            let out = core.shutdown();
            emit(&events, out);
            break;
        } else {
            core.handle(command)
        };
        emit(&events, out);
    }
}

fn emit(events: &SyncSender<Event>, out: Vec<Event>) {
    for event in out {
        let _ = events.try_send(event);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::channel;
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;
    use crate::fs_watch::FileStamp;
    use crate::library_sources::{ScanMode, SourceEntry};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    fn root(name: &str) -> PathBuf {
        PathBuf::from(format!(r"C:\Media\{name}"))
    }

    fn stamp(second: u64) -> FileStamp {
        FileStamp {
            modified: UNIX_EPOCH + Duration::from_secs(second),
            size: 4,
        }
    }

    fn added(root_path: &Path, dir: &str, name: &str) -> FsWatchEvent {
        FsWatchEvent::Added {
            root: root_path.to_path_buf(),
            path: root_path.join(dir).join(name),
            stamp: stamp(1),
        }
    }

    fn changed(root_path: &Path, dir: &str, name: &str) -> FsWatchEvent {
        FsWatchEvent::Changed {
            root: root_path.to_path_buf(),
            path: root_path.join(dir).join(name),
            before: stamp(1),
            after: stamp(2),
        }
    }

    fn removed(root_path: &Path, dir: &str, name: &str) -> FsWatchEvent {
        FsWatchEvent::Removed {
            root: root_path.to_path_buf(),
            path: root_path.join(dir).join(name),
            stamp: stamp(2),
        }
    }

    fn due(root_path: &Path, generation: u64) -> SchedulerEvent {
        SchedulerEvent::Due {
            root: root_path.to_path_buf(),
            reason: ScanReason::Watched,
            generation,
        }
    }

    fn config(id: i64, path: &Path, enabled: bool) -> SourceConfig {
        SourceConfig {
            id,
            path: path.to_path_buf(),
            enabled,
            watched: true,
        }
    }

    #[derive(Debug, Default)]
    struct FakeWatcher {
        roots: Vec<PathBuf>,
        polls: VecDeque<Vec<FsWatchEvent>>,
        errors: BTreeMap<String, String>,
    }

    impl FakeWatcher {
        fn script(&mut self, batch: Vec<FsWatchEvent>) {
            self.polls.push_back(batch);
        }
    }

    impl WatchSource for FakeWatcher {
        fn set_roots(&mut self, roots: &[PathBuf]) {
            self.roots = roots.to_vec();
        }

        fn poll(&mut self, _now: Instant) -> Vec<FsWatchEvent> {
            self.polls.pop_front().unwrap_or_default()
        }

        fn root_error(&self, root: &Path) -> Option<String> {
            self.errors.get(&path_key(root)).cloned()
        }
    }

    #[derive(Debug, Default)]
    struct FakeScheduler {
        added: Vec<SourceSpec>,
        rescans: Vec<PathBuf>,
        diffs: usize,
        diff_cancel: Option<(PathBuf, u64)>,
        observed: Vec<(PathBuf, bool)>,
        ticks: VecDeque<Vec<SchedulerEvent>>,
        valid: BTreeSet<u64>,
        current: u64,
        shut_down: bool,
    }

    impl FakeScheduler {
        fn script_tick(&mut self, events: Vec<SchedulerEvent>) {
            self.ticks.push_back(events);
        }

        fn issue(&mut self, root: &Path) -> u64 {
            self.current += 1;
            self.valid.insert(self.current);
            self.script_tick(vec![due(root, self.current)]);
            self.current
        }
    }

    impl ScanSchedulerSource for FakeScheduler {
        fn add_source(&mut self, spec: SourceSpec) -> bool {
            self.added.push(spec);
            true
        }

        fn apply_source_diff(&mut self, _diff: &SourceDiff) -> Vec<SchedulerEvent> {
            self.diffs += 1;
            self.diff_cancel
                .take()
                .map(|(root, generation)| SchedulerEvent::Cancelled { root, generation })
                .into_iter()
                .collect()
        }

        fn request_rescan(&mut self, root: &Path) -> bool {
            self.rescans.push(root.to_path_buf());
            true
        }

        fn tick(&mut self, _now: Instant) -> Vec<SchedulerEvent> {
            self.ticks.pop_front().unwrap_or_default()
        }

        fn observe(&mut self, root: &Path, mtime: Option<SystemTime>) -> Vec<SchedulerEvent> {
            self.observed.push((root.to_path_buf(), mtime.is_some()));
            Vec::new()
        }

        fn started(&self, root: &Path, generation: u64) -> Vec<SchedulerEvent> {
            self.valid
                .contains(&generation)
                .then(|| SchedulerEvent::Started {
                    root: root.to_path_buf(),
                    generation,
                })
                .into_iter()
                .collect()
        }

        fn finished(
            &mut self,
            root: &Path,
            generation: u64,
            stats: ScanStats,
            _now: Instant,
        ) -> Vec<SchedulerEvent> {
            self.valid
                .contains(&generation)
                .then(|| SchedulerEvent::Finished {
                    root: root.to_path_buf(),
                    generation,
                    stats,
                })
                .into_iter()
                .collect()
        }

        fn failed(
            &mut self,
            root: &Path,
            generation: u64,
            message: &str,
            _now: Instant,
        ) -> Vec<SchedulerEvent> {
            self.valid
                .contains(&generation)
                .then(|| SchedulerEvent::Failed {
                    root: root.to_path_buf(),
                    generation,
                    message: message.to_owned(),
                })
                .into_iter()
                .collect()
        }

        fn shutdown(&mut self) -> Vec<SchedulerEvent> {
            self.shut_down = true;
            vec![SchedulerEvent::Idle { next_due: None }]
        }
    }

    #[derive(Debug, Default)]
    struct FakeSinkState {
        requests: Vec<ScanRequest>,
        cancelled: Vec<(PathBuf, u64)>,
    }

    struct FakeSink {
        state: Arc<Mutex<FakeSinkState>>,
    }

    impl FakeSink {
        fn new() -> (Self, Arc<Mutex<FakeSinkState>>) {
            let state = Arc::new(Mutex::new(FakeSinkState::default()));
            (
                Self {
                    state: Arc::clone(&state),
                },
                state,
            )
        }
    }

    impl ScanRequestSink for FakeSink {
        fn request_scan(&self, request: ScanRequest) {
            self.state.lock().unwrap().requests.push(request);
        }

        fn cancel_scan(&self, root: &Path, generation: u64) {
            self.state
                .lock()
                .unwrap()
                .cancelled
                .push((root.to_path_buf(), generation));
        }
    }

    fn core(
        watcher: FakeWatcher,
        scheduler: FakeScheduler,
        sink: FakeSink,
    ) -> WatchCore<FakeWatcher, FakeScheduler, FakeSink> {
        WatchCore::new(watcher, scheduler, sink)
    }

    #[test]
    fn add_change_remove_coalesce_per_directory_and_root() {
        let a = root("A");
        let (sink, state) = FakeSink::new();
        let mut watcher = FakeWatcher::default();
        watcher.script(vec![
            added(&a, "d1", "one.mkv"),
            added(&a, "d1", "two.mkv"),
            changed(&a, "d2", "three.mkv"),
            removed(&a, "d2", "four.mkv"),
        ]);
        let mut scheduler = FakeScheduler::default();
        let generation = scheduler.issue(&a);
        let mut service = core(watcher, scheduler, sink);
        assert!(service
            .handle(Command::SetSources(vec![config(1, &a, true)]))
            .is_empty());

        let events = service.handle(Command::Tick {
            now: Instant::now(),
        });
        assert_eq!(service.scheduler.rescans.len(), 4, "one request per event");
        let requests = &state.lock().unwrap().requests;
        assert_eq!(requests.len(), 1, "coalesced to one issued scan");
        assert_eq!(requests[0].root, a);
        assert_eq!(requests[0].generation, generation);
        assert_eq!(
            requests[0].directories,
            vec![a.join("d1"), a.join("d2")],
            "duplicate directories collapsed"
        );
        assert!(matches!(
            &events[0],
            Event::ScanQueued { generation: g, directories, .. }
                if *g == generation && directories.len() == 2
        ));
    }

    #[test]
    fn source_diff_updates_roots_and_cancels_stopped_scans() {
        let a = root("A");
        let b = root("B");
        let (sink, state) = FakeSink::new();
        let scheduler = FakeScheduler {
            diff_cancel: Some((b.clone(), 7)),
            ..Default::default()
        };
        let mut service = core(FakeWatcher::default(), scheduler, sink);
        service.handle(Command::SetSources(vec![
            config(1, &a, true),
            config(2, &b, true),
        ]));
        assert_eq!(service.watcher.roots, vec![a.clone(), b.clone()]);

        let diff = SourceDiff {
            rescan: vec![SourceEntry {
                id: 3,
                path: root("C"),
                path_key: path_key(&root("C")),
                name: "C".into(),
                enabled: true,
                mode: ScanMode::Recursive,
                include: Vec::new(),
                exclude: Vec::new(),
                language: None,
                last_scan: None,
                missing: false,
            }],
            stop: vec![2],
        };
        let events = service.handle(Command::ApplySourceDiff(diff));
        assert_eq!(service.scheduler.diffs, 1);
        assert_eq!(service.watcher.roots, vec![a, root("C")]);
        assert!(events.is_empty(), "cancellation is not a host-facing event");
        assert_eq!(state.lock().unwrap().cancelled, vec![(b, 7)]);
    }

    #[test]
    fn watcher_errors_are_reported_and_missing_root_suspends_resumes() {
        let a = root("A");
        let (sink, _state) = FakeSink::new();
        let mut watcher = FakeWatcher::default();
        watcher.script(vec![FsWatchEvent::Error {
            root: a.clone(),
            message: "access denied".into(),
        }]);
        watcher
            .errors
            .insert(path_key(&a), "access denied".to_owned());
        let service = core(watcher, FakeScheduler::default(), sink);
        let mut service = service;
        service.handle(Command::SetSources(vec![config(1, &a, true)]));

        let events = service.handle(Command::Tick {
            now: Instant::now(),
        });
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::Error { message, .. } if message == "access denied")));
        assert_eq!(
            service.scheduler.observed,
            vec![(a.clone(), false)],
            "failing root is suspended"
        );

        service.watcher.errors.clear();
        let events = service.handle(Command::Tick {
            now: Instant::now(),
        });
        assert!(events.is_empty(), "resume emits no direct event");
        assert_eq!(
            service.scheduler.observed,
            vec![(a.clone(), false), (a.clone(), true)],
            "recovered root is resumed"
        );
    }

    #[test]
    fn debounce_holds_events_until_the_watcher_releases_them() {
        let a = root("A");
        let (sink, state) = FakeSink::new();
        let mut watcher = FakeWatcher::default();
        watcher.script(Vec::new());
        watcher.script(vec![added(&a, "d", "clip.mkv")]);
        let mut scheduler = FakeScheduler {
            current: 1,
            ..Default::default()
        };
        scheduler.valid.insert(1);
        scheduler.script_tick(vec![SchedulerEvent::Idle { next_due: None }]);
        scheduler.script_tick(vec![due(&a, 1)]);
        let mut service = core(watcher, scheduler, sink);
        service.handle(Command::SetSources(vec![config(1, &a, true)]));

        let first = service.handle(Command::Tick {
            now: Instant::now(),
        });
        assert!(
            first.iter().all(|e| !matches!(e, Event::ScanQueued { .. })),
            "no scan while changes are debounced"
        );
        assert!(state.lock().unwrap().requests.is_empty());
        let second = service.handle(Command::Tick {
            now: Instant::now(),
        });
        assert!(second.iter().any(|e| matches!(e, Event::ScanQueued { .. })));
        assert_eq!(state.lock().unwrap().requests.len(), 1);
    }

    #[test]
    fn idle_and_result_events_are_forwarded_and_stale_generations_rejected() {
        let a = root("A");
        let (sink, _state) = FakeSink::new();
        let mut scheduler = FakeScheduler::default();
        let generation = 1;
        scheduler.valid.insert(generation);
        scheduler.script_tick(vec![
            due(&a, generation),
            SchedulerEvent::Idle {
                next_due: Some(Instant::now()),
            },
        ]);
        let mut service = core(FakeWatcher::default(), scheduler, sink);
        service.handle(Command::SetSources(vec![config(1, &a, true)]));

        let events = service.handle(Command::Tick {
            now: Instant::now(),
        });
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::Idle { next_due: Some(_) })));

        let stale = service.handle(Command::ScanFinished {
            root: a.clone(),
            generation: generation + 1,
            stats: ScanStats::default(),
            now: Instant::now(),
        });
        assert!(
            stale.is_empty(),
            "late result from another generation dropped"
        );
        let fresh = service.handle(Command::ScanFinished {
            root: a.clone(),
            generation,
            stats: ScanStats::default(),
            now: Instant::now(),
        });
        assert!(fresh
            .iter()
            .any(|e| matches!(e, Event::ScanFinished { .. })));
    }

    #[test]
    fn real_components_coordinate_with_a_fake_sink() {
        let dir = std::env::temp_dir().join(format!(
            "nova-watch-service-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (sink, state) = FakeSink::new();
        let mut core = WatchCore::new(
            FsWatcher::new(WatchConfig::default()),
            ScanScheduler::new(SchedulerConfig::default()),
            sink,
        );
        core.handle(Command::SetSources(vec![config(1, &dir, true)]));
        let events = core.handle(Command::Tick {
            now: Instant::now(),
        });
        assert!(events.iter().any(|e| matches!(e, Event::ScanQueued { .. })));
        assert_eq!(state.lock().unwrap().requests.len(), 1);
        assert_eq!(state.lock().unwrap().requests[0].root, dir);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    struct BlockingCore {
        release: Receiver<()>,
    }

    impl Core for BlockingCore {
        fn handle(&mut self, _command: Command) -> Vec<Event> {
            let _ = self.release.recv();
            Vec::new()
        }

        fn shutdown(&mut self) -> Vec<Event> {
            Vec::new()
        }
    }

    #[test]
    fn command_queue_is_bounded_and_shutdown_closes_events() {
        let (release_tx, release_rx) = channel::<()>();
        let mut service = WatchService::spawn_core(BlockingCore {
            release: release_rx,
        })
        .unwrap();
        let mut full = false;
        for _ in 0..COMMAND_CAPACITY + 4 {
            match service.send(Command::Tick {
                now: Instant::now(),
            }) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => full = true,
                Err(TrySendError::Disconnected(_)) => panic!("worker disconnected"),
            }
        }
        assert!(full, "bounded command queue rejected excess commands");
        for _ in 0..COMMAND_CAPACITY {
            let _ = release_tx.send(());
        }
        service.shutdown();
        assert!(matches!(
            service.try_recv(),
            Err(TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn shutdown_emits_idle_none_and_ignores_later_commands() {
        let a = root("A");
        let (sink, _state) = FakeSink::new();
        let mut service = core(FakeWatcher::default(), FakeScheduler::default(), sink);
        service.handle(Command::SetSources(vec![config(1, &a, true)]));
        let events = service.handle(Command::Shutdown);
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::Idle { next_due: None })));
        assert!(service.handle(Command::Shutdown).is_empty());
        assert!(service
            .handle(Command::Tick {
                now: Instant::now()
            })
            .is_empty());
    }
}

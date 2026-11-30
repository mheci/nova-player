//! UI-free background library indexer.
//!
//! The worker thread owns the SQLite connection and all folder access. Callers
//! only send bounded commands and drain bounded events, so no GPUI, network or
//! provider code runs here. A scan never deletes an item: files missing from a
//! completed scan are flagged and keep their watch state.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{
    sync_channel, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError,
};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::artwork::ArtworkCache;
use crate::artwork_bridge::{self, ArtworkRequest, ArtworkRole};
use crate::diag;
use crate::library::{self, LibraryItem, LocalMetadata, MediaKind, SidecarContext};
use crate::library_db::{Item, ItemInput, LibraryDb, SourceInput, WatchState};
use crate::library_scan;
use crate::media_tags;
use crate::player::path_key;
use crate::probe::{self, FfprobeProber, ProbeErrorKind, Prober};
use crate::settings::Settings;

const COMMAND_CAPACITY: usize = 16;
const EVENT_CAPACITY: usize = 256;
const PROGRESS_STEP: usize = 8;
const ENRICH_RESULT_CAPACITY: usize = 256;
const ENRICH_POLL: Duration = Duration::from_millis(10);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const DROP_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(50);

#[derive(Debug)]
pub enum Command {
    Load,
    Scan(PathBuf),
    /// Opt-in probe enrichment. `None` means every indexed item; explicit paths
    /// are deduplicated and filtered before any probe is started.
    Enrich {
        paths: Option<Vec<PathBuf>>,
        options: EnrichOptions,
    },
    Cancel,
    Shutdown,
}

/// Bounds for one enrichment batch. Worker count is clamped to 1-2.
#[derive(Debug, Clone)]
pub struct EnrichOptions {
    pub workers: usize,
    pub per_file: Duration,
    pub budget: Duration,
}

impl Default for EnrichOptions {
    fn default() -> Self {
        Self {
            workers: 1,
            per_file: Duration::from_secs(5),
            budget: Duration::from_secs(60),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Started,
    Progress {
        found: usize,
        indexed: usize,
    },
    ItemIndexed {
        entry: Box<LibraryEntry>,
    },
    Snapshot(Vec<LibraryEntry>),
    Finished {
        stats: ScanStats,
    },
    /// Full metadata for the host or a DB v3 provider table. The library DB
    /// only keeps title/kind/path, so the richer fields live in this event.
    ItemEnriched {
        path: PathBuf,
        item: Box<LibraryItem>,
    },
    EnrichProgress {
        found: usize,
        enriched: usize,
    },
    EnrichFinished {
        enriched: usize,
        skipped: usize,
        failed: usize,
        timed_out: usize,
    },
    Failed {
        message: String,
    },
    Cancelled,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanStats {
    pub found: usize,
    pub indexed: usize,
    /// Items of this source that were not seen on a completed scan.
    pub missing: usize,
    /// Files that could not be written to the index.
    pub failed: usize,
    /// Files kept despite an unreadable name or NFO sidecar.
    pub issues: usize,
}

/// One indexed file with the watch facts and local poster needed by the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryEntry {
    pub item: LibraryItem,
    pub watched: bool,
    pub last_played_at: Option<u64>,
    pub poster: Option<PathBuf>,
}

/// ADR 0007 location of the single-owner library database.
pub fn db_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("nova-player").join("library.sqlite3")
}

/// Owns the indexer thread. Dropping it requests shutdown, waits briefly, then
/// detaches; a detached worker stops at its next cancellation check and exits.
pub struct LibraryWorker {
    commands: Option<SyncSender<Command>>,
    events: Receiver<Event>,
    join: Option<JoinHandle<()>>,
    exited: Arc<AtomicBool>,
}

/// Flips the exit flag even when the worker panics, so waiters never hang.
struct SignalExit(Arc<AtomicBool>);

impl Drop for SignalExit {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn wait_for_exit(exited: &AtomicBool, timeout: Duration) -> bool {
    let deadline = Instant::now()
        .checked_add(timeout)
        .unwrap_or_else(Instant::now);
    while !exited.load(Ordering::Acquire) {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(2));
    }
    true
}

impl LibraryWorker {
    pub fn spawn(db_path: PathBuf, settings: &Settings) -> std::io::Result<Self> {
        Self::spawn_with_prober(db_path, settings, Arc::new(FfprobeProber))
    }

    /// Same worker with an injected prober, used by tests and by hosts that
    /// already own a probe cache.
    pub fn spawn_with_prober(
        db_path: PathBuf,
        settings: &Settings,
        prober: Arc<dyn Prober>,
    ) -> std::io::Result<Self> {
        let (command_tx, command_rx) = sync_channel(COMMAND_CAPACITY);
        let (event_tx, event_rx) = sync_channel(EVENT_CAPACITY);
        let resume = ResumeIndex::new(settings);
        let exited = Arc::new(AtomicBool::new(false));
        let worker_exited = Arc::clone(&exited);
        let join = thread::Builder::new()
            .name("nova-library-index".into())
            .spawn(move || {
                let _signal = SignalExit(worker_exited);
                run(db_path, resume, command_rx, Events::new(event_tx), prober);
            })?;
        Ok(Self {
            commands: Some(command_tx),
            events: event_rx,
            join: Some(join),
            exited,
        })
    }

    /// Non-blocking so a full command queue never freezes the caller.
    pub fn send(&self, command: Command) -> Result<(), TrySendError<Command>> {
        match &self.commands {
            Some(commands) => commands.try_send(command),
            None => Err(TrySendError::Disconnected(command)),
        }
    }

    pub fn events(&self) -> &Receiver<Event> {
        &self.events
    }

    pub fn try_recv(&self) -> Result<Event, TryRecvError> {
        self.events.try_recv()
    }

    /// Request shutdown without waiting. Closing the command channel never
    /// blocks, even when it is full of scans. Detached worker and probe threads
    /// stop at their next cancellation check and exit on their own.
    pub fn shutdown_now(&mut self) {
        self.commands.take();
        // Dropping the handle detaches the thread instead of joining it.
        self.join.take();
    }

    /// Request shutdown and wait up to `timeout` for the worker to exit.
    /// Returns `true` when it exited in time; otherwise it stays detached.
    pub fn shutdown_timeout(&mut self, timeout: Duration) -> bool {
        self.commands.take();
        if !wait_for_exit(&self.exited, timeout) {
            return false;
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        true
    }

    /// Explicit shutdown: waits up to [`SHUTDOWN_TIMEOUT`] and detaches if the
    /// worker is still busy.
    pub fn shutdown(&mut self) {
        let _ = self.shutdown_timeout(SHUTDOWN_TIMEOUT);
    }
}

impl Drop for LibraryWorker {
    fn drop(&mut self) {
        // Bounded so a long scan or probe cannot stall the UI thread.
        self.shutdown_timeout(DROP_SHUTDOWN_TIMEOUT);
    }
}

enum Interrupt {
    Cancel,
    Shutdown,
    Disconnected,
}

enum ScanEnd {
    Done(ScanStats),
    Failed(String),
    Interrupted(Interrupt),
}

#[derive(Default)]
struct EnrichCounters {
    found: usize,
    enriched: usize,
    skipped: usize,
    failed: usize,
    timed_out: usize,
    last_progress: usize,
}

/// Shared by the worker thread and its bounded probe threads. A rescan bumps
/// the generation so any probe still in flight is discarded.
struct EnrichShared {
    cancel: AtomicBool,
    generation: AtomicU64,
    /// Paths already queued in this generation; prevents duplicate probes.
    claimed: Mutex<HashSet<String>>,
}

enum EnrichResult {
    Ok {
        generation: u64,
        item: Box<LibraryItem>,
    },
    Failed {
        generation: u64,
        kind: ProbeErrorKind,
        message: String,
    },
    Skipped {
        generation: u64,
    },
    Done {
        generation: u64,
    },
}

struct EnrichJob {
    workers: usize,
    done: usize,
    skipped: usize,
    queue: Arc<Mutex<VecDeque<PathBuf>>>,
    /// Existing DB rows by path key; enrichment never creates new items.
    index: HashMap<String, Item>,
    threads: Vec<JoinHandle<()>>,
}

fn run(
    db_path: PathBuf,
    resume: ResumeIndex,
    commands: Receiver<Command>,
    mut events: Events,
    prober: Arc<dyn Prober>,
) {
    let db = match LibraryDb::open(&db_path) {
        Ok(db) => Some(db),
        Err(error) => {
            events.terminal(Event::Failed {
                message: format!("open library database: {error}"),
            });
            None
        }
    };
    let shared = Arc::new(EnrichShared {
        cancel: AtomicBool::new(false),
        generation: AtomicU64::new(0),
        claimed: Mutex::new(HashSet::new()),
    });
    let (result_tx, result_rx) = sync_channel(ENRICH_RESULT_CAPACITY);
    let mut pending = VecDeque::new();
    let mut job: Option<EnrichJob> = None;
    let mut counters = EnrichCounters::default();

    loop {
        // Probes report back on their own channel; draining it here keeps the
        // single DB owner on this thread and never holds up a scan command.
        while let Ok(result) = result_rx.try_recv() {
            let generation = match &result {
                EnrichResult::Ok { generation, .. }
                | EnrichResult::Failed { generation, .. }
                | EnrichResult::Skipped { generation }
                | EnrichResult::Done { generation } => *generation,
            };
            let stale = shared.cancel.load(Ordering::SeqCst)
                || shared.generation.load(Ordering::SeqCst) != generation;
            if !stale {
                match &result {
                    EnrichResult::Ok { item, .. } => {
                        if let Some(db) = db.as_ref() {
                            if let Some(active) = job.as_ref() {
                                persist_enriched(db, &active.index, item);
                            }
                        }
                        events.incremental(Event::ItemEnriched {
                            path: item.path.clone(),
                            item: Box::new((**item).clone()),
                        });
                        counters.enriched += 1;
                        if counters.enriched % PROGRESS_STEP == 0 {
                            counters.last_progress = counters.enriched;
                            events.incremental(Event::EnrichProgress {
                                found: counters.found,
                                enriched: counters.enriched,
                            });
                        }
                    }
                    EnrichResult::Failed { kind, message, .. } => {
                        counters.failed += 1;
                        if *kind == ProbeErrorKind::Timeout {
                            counters.timed_out += 1;
                        }
                        diag::warn(format_args!("library probe failed: {message}"));
                    }
                    EnrichResult::Skipped { .. } => counters.skipped += 1,
                    EnrichResult::Done { .. } => {}
                }
            }
            if matches!(result, EnrichResult::Done { .. }) {
                if let Some(active) = job.as_mut() {
                    active.done += 1;
                    if active.done == active.workers {
                        finish_enrich(stale, job.take(), &mut counters, &mut events);
                    }
                }
            }
        }

        let command = match pending.pop_front() {
            Some(command) => Some(command),
            None => match commands.recv_timeout(ENRICH_POLL) {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => None,
            },
        };
        let Some(command) = command else {
            // Closed queue: stop in-flight probes at their next check.
            shared.cancel.store(true, Ordering::SeqCst);
            break;
        };
        match command {
            Command::Shutdown => {
                shared.cancel.store(true, Ordering::SeqCst);
                if let Some(active) = job.take() {
                    for handle in active.threads {
                        let _ = handle.join();
                    }
                }
                break;
            }
            Command::Load => match db.as_ref() {
                Some(db) => match load_snapshot(db) {
                    Ok(snapshot) => events.terminal(Event::Snapshot(snapshot)),
                    Err(error) => events.terminal(Event::Failed { message: error }),
                },
                None => events.terminal(Event::Failed {
                    message: "library database is unavailable".into(),
                }),
            },
            Command::Cancel => {
                shared.cancel.store(true, Ordering::SeqCst);
                if !pending.is_empty() {
                    pending.clear();
                    events.terminal(Event::Cancelled);
                }
            }
            Command::Scan(root) => {
                shared.generation.fetch_add(1, Ordering::SeqCst);
                shared.cancel.store(true, Ordering::SeqCst);
                if let Ok(mut claimed) = shared.claimed.lock() {
                    claimed.clear();
                }
                let outcome = match db.as_ref() {
                    Some(db) => scan_root(
                        db,
                        &resume,
                        &root,
                        &commands,
                        &mut events,
                        &mut pending,
                        &shared,
                    ),
                    None => ScanEnd::Failed("library database is unavailable".into()),
                };
                match outcome {
                    ScanEnd::Done(stats) => {
                        let snapshot = db.as_ref().map_or(Ok(Vec::new()), load_snapshot);
                        match snapshot {
                            Ok(snapshot) => {
                                events.terminal(Event::Snapshot(snapshot));
                                events.terminal(Event::Finished { stats });
                            }
                            Err(error) => events.terminal(Event::Failed { message: error }),
                        }
                    }
                    ScanEnd::Failed(message) => events.terminal(Event::Failed { message }),
                    ScanEnd::Interrupted(interrupt) => {
                        events.terminal(Event::Cancelled);
                        match interrupt {
                            Interrupt::Shutdown | Interrupt::Disconnected => break,
                            Interrupt::Cancel => {}
                        }
                    }
                }
            }
            Command::Enrich { paths, options } => {
                if job.is_some() {
                    pending.push_back(Command::Enrich { paths, options });
                    continue;
                }
                let Some(db) = db.as_ref() else {
                    events.terminal(Event::Failed {
                        message: "library database is unavailable".into(),
                    });
                    continue;
                };
                match start_enrich(db, paths, options, &shared, &result_tx, &prober) {
                    Ok(Some(started)) => {
                        counters.found = started.queue.lock().map(|queue| queue.len()).unwrap_or(0);
                        job = Some(started);
                    }
                    Ok(None) => events.terminal(Event::EnrichFinished {
                        enriched: 0,
                        skipped: 0,
                        failed: 0,
                        timed_out: 0,
                    }),
                    Err(message) => events.terminal(Event::Failed { message }),
                }
            }
        }
    }
}

fn finish_enrich(
    stale: bool,
    active: Option<EnrichJob>,
    counters: &mut EnrichCounters,
    events: &mut Events,
) {
    if let Some(active) = active {
        for handle in active.threads {
            let _ = handle.join();
        }
        counters.skipped += active.skipped;
        counters.skipped += active.queue.lock().map(|queue| queue.len()).unwrap_or(0);
    }
    if stale {
        // A rescan or cancel invalidated this batch: nothing was persisted or
        // emitted for it, so the host must not treat results as current.
        events.terminal(Event::Cancelled);
    } else {
        if counters.last_progress != counters.enriched {
            events.incremental(Event::EnrichProgress {
                found: counters.found,
                enriched: counters.enriched,
            });
        }
        events.terminal(Event::EnrichFinished {
            enriched: counters.enriched,
            skipped: counters.skipped,
            failed: counters.failed,
            timed_out: counters.timed_out,
        });
    }
    *counters = EnrichCounters::default();
}

fn start_enrich(
    db: &LibraryDb,
    paths: Option<Vec<PathBuf>>,
    options: EnrichOptions,
    shared: &Arc<EnrichShared>,
    result_tx: &SyncSender<EnrichResult>,
    prober: &Arc<dyn Prober>,
) -> Result<Option<EnrichJob>, String> {
    let generation = shared.generation.load(Ordering::SeqCst);
    let index: HashMap<String, Item> = db
        .items()
        .map_err(|error| format!("load items: {error}"))?
        .into_iter()
        .map(|item| (path_key(Path::new(&item.path)), item))
        .collect();
    let candidates = match paths {
        Some(paths) => paths,
        None => index
            .values()
            .map(|item| PathBuf::from(&item.path))
            .collect(),
    };
    let mut queue = VecDeque::new();
    let mut skipped = 0;
    {
        let mut claimed = shared.claimed.lock().unwrap();
        for path in candidates {
            let key = path_key(&path);
            if !enrichable(&path) || claimed.contains(&key) {
                skipped += 1;
                continue;
            }
            claimed.insert(key);
            queue.push_back(path);
        }
    }
    if queue.is_empty() {
        return Ok(None);
    }

    shared.cancel.store(false, Ordering::SeqCst);
    let queue = Arc::new(Mutex::new(queue));
    let workers = options.workers.clamp(1, 2);
    let deadline = Instant::now()
        .checked_add(options.budget)
        .unwrap_or_else(Instant::now);
    let mut threads = Vec::with_capacity(workers);
    for index in 0..workers {
        let (queue, worker_shared, tx, prober) = (
            Arc::clone(&queue),
            Arc::clone(shared), // keep the original for spawn-error cancellation
            result_tx.clone(),
            Arc::clone(prober),
        );
        let timeout = options.per_file;
        match thread::Builder::new()
            .name(format!("nova-library-enrich-{index}"))
            .spawn(move || {
                enrich_loop(
                    queue,
                    worker_shared,
                    tx,
                    prober,
                    timeout,
                    deadline,
                    generation,
                )
            }) {
            Ok(handle) => threads.push(handle),
            Err(error) => {
                shared.cancel.store(true, Ordering::SeqCst);
                return Err(format!("spawn enrichment worker: {error}"));
            }
        }
    }
    Ok(Some(EnrichJob {
        workers,
        done: 0,
        skipped,
        queue,
        index,
        threads,
    }))
}

fn enrich_loop(
    queue: Arc<Mutex<VecDeque<PathBuf>>>,
    shared: Arc<EnrichShared>,
    tx: SyncSender<EnrichResult>,
    prober: Arc<dyn Prober>,
    timeout: Duration,
    deadline: Instant,
    generation: u64,
) {
    loop {
        if shared.cancel.load(Ordering::SeqCst)
            || shared.generation.load(Ordering::SeqCst) != generation
            || Instant::now() >= deadline
        {
            break;
        }
        let Some(path) = queue.lock().unwrap().pop_front() else {
            break;
        };
        if !enrichable(&path) {
            let _ = tx.send(EnrichResult::Skipped { generation });
            continue;
        }
        let outcome = enrich_one(&path, prober.as_ref(), timeout);
        if shared.cancel.load(Ordering::SeqCst)
            || shared.generation.load(Ordering::SeqCst) != generation
        {
            break;
        }
        let result = match outcome {
            Ok(item) => EnrichResult::Ok {
                generation,
                item: Box::new(item),
            },
            Err((kind, message)) => EnrichResult::Failed {
                generation,
                kind,
                message,
            },
        };
        if tx.send(result).is_err() {
            break;
        }
    }
    let _ = tx.send(EnrichResult::Done { generation });
}

fn enrichable(path: &Path) -> bool {
    !probe::classify_source(path).is_remote()
        && crate::player::is_media(path)
        && !crate::player::is_playlist(path)
        && path.is_file()
}

fn enrich_one(
    path: &Path,
    prober: &dyn Prober,
    timeout: Duration,
) -> Result<LibraryItem, (ProbeErrorKind, String)> {
    let json = prober
        .probe_json(path, timeout)
        .map_err(|error| (error.kind, error.message))?;
    // Validate once before rebuilding; `enrich_item_from_probe` applies the
    // NFO > embedded > filename precedence to the same JSON.
    media_tags::parse_ffprobe_json(&json)
        .map_err(|error| (ProbeErrorKind::InvalidMetadata, error.message))?;
    let folder = path.parent().unwrap_or_else(|| Path::new("."));
    let mut item = LibraryItem {
        path: path.to_path_buf(),
        kind: MediaKind::Other,
        metadata: LocalMetadata::default(),
        metadata_issue: None,
        sidecars: library::load_sidecar_context(folder),
    };
    library::enrich_item_from_probe(&mut item, &json)
        .map_err(|error| (ProbeErrorKind::InvalidMetadata, error))?;
    Ok(item)
}

/// Only the fields the current schema owns are persisted: richer metadata is
/// in `Event::ItemEnriched` for the host or the future DB v3 provider tables.
fn persist_enriched(db: &LibraryDb, index: &HashMap<String, Item>, item: &LibraryItem) {
    let Some(existing) = index.get(&path_key(&item.path)) else {
        return;
    };
    let input = ItemInput {
        source_id: existing.source_id,
        path: existing.path.clone(),
        kind: if item.kind == MediaKind::Other {
            existing.kind.clone()
        } else {
            kind_string(item.kind).into()
        },
        title: item
            .metadata
            .title
            .clone()
            .or_else(|| existing.title.clone()),
    };
    if let Err(error) = db.upsert_item(input) {
        diag::warn(format_args!(
            "could not persist enriched metadata for {}: {error}",
            item.path.display()
        ));
    }
}

fn scan_root(
    db: &LibraryDb,
    resume: &ResumeIndex,
    root: &Path,
    commands: &Receiver<Command>,
    events: &mut Events,
    pending: &mut VecDeque<Command>,
    shared: &EnrichShared,
) -> ScanEnd {
    events.terminal(Event::Started);
    if let Some(interrupt) = take_interrupt(commands, pending, shared) {
        return ScanEnd::Interrupted(interrupt);
    }

    let roots = [root.to_path_buf()];
    let paths = match library_scan::scan(&roots) {
        Ok(paths) => paths,
        Err(error) => return ScanEnd::Failed(error.to_string()),
    };

    let mut stats = ScanStats {
        found: paths.len(),
        ..ScanStats::default()
    };
    let mut progress = Progress::new(stats.found);

    if let Some(interrupt) = take_interrupt(commands, pending, shared) {
        return ScanEnd::Interrupted(interrupt);
    }

    let source = match db.upsert_source(SourceInput {
        path: root.to_string_lossy().into_owned(),
        name: root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned()),
        enabled: true,
    }) {
        Ok(source) => source,
        Err(error) => return ScanEnd::Failed(format!("upsert source: {error}")),
    };
    let existing: HashSet<String> = match source_paths(db, source.id) {
        Ok(paths) => paths.into_iter().map(|(_, path)| path).collect(),
        Err(error) => return ScanEnd::Failed(error),
    };

    // `library_scan` walks a whole root at once; the cancel checks sit between
    // files, where the expensive parsing and writes happen. Sidecars belong to
    // the folder, so load each folder once even when it holds many episodes.
    let mut seen = HashSet::new();
    let mut sidecars: HashMap<String, SidecarContext> = HashMap::new();
    let artwork_cache = ArtworkCache::default();
    for path in &paths {
        if let Some(interrupt) = take_interrupt(commands, pending, shared) {
            return ScanEnd::Interrupted(interrupt);
        }
        let key = path_key(path);
        seen.insert(key.clone());

        if !path.is_file() {
            diag::warn(format_args!(
                "library file disappeared during scan: {}",
                path.display()
            ));
            continue;
        }

        let folder = path.parent().unwrap_or_else(|| Path::new("."));
        let folder_key = path_key(folder);
        let context = sidecars
            .entry(folder_key)
            .or_insert_with(|| library::load_sidecar_context(folder))
            .clone();
        for issue in &context.issues {
            stats.issues += 1;
            diag::warn(format_args!("{issue}"));
        }
        // ffprobe JSON is not produced here; callers that have it can hand it
        // to `local_item_with_probe` or `enrich_item_from_probe` instead of
        // making the worker probe every file.
        let item = item_for_path(path, &context);
        if let Some(issue) = item.metadata_issue.as_deref() {
            stats.issues += 1;
            diag::warn(format_args!("{issue}"));
        }
        let input = ItemInput {
            source_id: source.id,
            path: path.to_string_lossy().into_owned(),
            kind: kind_string(item.kind).into(),
            title: item.metadata.title.clone(),
        };
        let indexed = match db.upsert_item(input) {
            Ok(indexed) => indexed,
            Err(error) => {
                stats.failed += 1;
                diag::error(format_args!("could not index {}: {error}", path.display()));
                continue;
            }
        };

        // Settings are a legacy source of resume data: only the first index of
        // an item may copy them, so a later DB value is never overwritten.
        if !existing.contains(&key) {
            if let Some(state) = resume.state_for(path) {
                if let Err(error) = db.save_watch_state(indexed.id, &state) {
                    stats.failed += 1;
                    diag::error(format_args!(
                        "could not migrate resume state for {}: {error}",
                        path.display()
                    ));
                }
            }
        }

        stats.indexed += 1;
        let state = match db.load_watch_state(indexed.id) {
            Ok(state) => state,
            Err(error) => {
                stats.failed += 1;
                diag::warn(format_args!(
                    "could not load watch state for {}: {error}",
                    path.display()
                ));
                None
            }
        };
        events.incremental(Event::ItemIndexed {
            entry: Box::new(library_entry(item, state.as_ref(), &artwork_cache)),
        });
        if let Some(event) = progress.update(stats.indexed) {
            events.incremental(event);
        }
    }

    // Only a complete scan may declare files missing; a cancelled or failed
    // scan proves nothing about the rest of the library.
    for (id, path) in match source_paths(db, source.id) {
        Ok(paths) => paths,
        Err(error) => return ScanEnd::Failed(error),
    } {
        let missing = !seen.contains(&path);
        match db.set_item_missing(id, missing) {
            Ok(_) => {
                if missing {
                    stats.missing += 1;
                }
            }
            Err(error) => return ScanEnd::Failed(format!("flag item {id} as missing: {error}")),
        }
    }

    if let Some(event) = progress.flush() {
        events.incremental(event);
    }
    ScanEnd::Done(stats)
}

fn source_paths(db: &LibraryDb, source_id: i64) -> Result<Vec<(i64, String)>, String> {
    let items = db.items().map_err(|error| format!("load items: {error}"))?;
    Ok(items
        .into_iter()
        .filter(|item| item.source_id == source_id)
        .map(|item| (item.id, path_key(Path::new(&item.path))))
        .collect())
}

fn load_snapshot(db: &LibraryDb) -> Result<Vec<LibraryEntry>, String> {
    let sources = db
        .sources()
        .map_err(|error| format!("load sources: {error}"))?;
    let enabled: HashSet<_> = sources
        .into_iter()
        .filter(|source| source.enabled)
        .map(|source| source.id)
        .collect();
    let items = db.items().map_err(|error| format!("load items: {error}"))?;
    let cache = ArtworkCache::default();
    let mut snapshot = Vec::new();
    for stored in items {
        if !enabled.contains(&stored.source_id)
            || db
                .is_item_missing(stored.id)
                .map_err(|error| format!("load missing state: {error}"))?
                .unwrap_or(false)
        {
            continue;
        }
        let state = db
            .load_watch_state(stored.id)
            .map_err(|error| format!("load watch state: {error}"))?;
        snapshot.push(library_entry(
            item_from_stored(&stored),
            state.as_ref(),
            &cache,
        ));
    }
    Ok(snapshot)
}

fn item_from_stored(item: &Item) -> LibraryItem {
    if let Ok(item) = library::local_item(Path::new(&item.path)) {
        return item;
    }
    let path = PathBuf::from(&item.path);
    let parsed = library::parse_name(item.title.as_deref().unwrap_or_else(|| {
        path.file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("Unknown")
    }));
    let kind = match item.kind.as_str() {
        "movie" => MediaKind::Movie,
        "episode" => MediaKind::Episode,
        "other" => MediaKind::Other,
        _ => parsed.kind,
    };
    LibraryItem {
        path,
        kind,
        metadata: LocalMetadata {
            title: item.title.clone().or(Some(parsed.title)),
            show_title: parsed.show_title,
            year: parsed.year,
            season: parsed.season,
            episode: parsed.episode,
            ..LocalMetadata::default()
        },
        metadata_issue: None,
        sidecars: SidecarContext::default(),
    }
}

fn library_entry(
    item: LibraryItem,
    state: Option<&WatchState>,
    cache: &ArtworkCache,
) -> LibraryEntry {
    let poster = artwork_bridge::resolve(&ArtworkRequest {
        item: &item,
        role: ArtworkRole::Poster,
        provider: None,
        policy: None,
        cache,
    })
    .file()
    .map(Path::to_path_buf);
    LibraryEntry {
        item,
        watched: state.is_some_and(|state| state.completed),
        last_played_at: state
            .filter(|state| state.last_played_at > 0)
            .map(|state| state.last_played_at as u64),
        poster,
    }
}

fn item_for_path(path: &Path, sidecars: &SidecarContext) -> LibraryItem {
    match library::local_item_with_probe(path, None, sidecars) {
        Ok(item) => item,
        Err(error) => {
            // Keep a playable file even when its name or NFO cannot be parsed.
            let stem = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("Unknown");
            let parsed = library::parse_name(stem);
            LibraryItem {
                path: path.to_path_buf(),
                kind: parsed.kind,
                metadata: LocalMetadata {
                    title: Some(parsed.title),
                    show_title: parsed.show_title,
                    year: parsed.year,
                    season: parsed.season,
                    episode: parsed.episode,
                    ..LocalMetadata::default()
                },
                metadata_issue: Some(error),
                sidecars: sidecars.clone(),
            }
        }
    }
}

fn kind_string(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Movie => "movie",
        MediaKind::Episode => "episode",
        MediaKind::Other => "other",
    }
}

fn take_interrupt(
    commands: &Receiver<Command>,
    pending: &mut VecDeque<Command>,
    shared: &EnrichShared,
) -> Option<Interrupt> {
    loop {
        match commands.try_recv() {
            Ok(Command::Load) => pending.push_back(Command::Load),
            Ok(Command::Scan(root)) => pending.push_back(Command::Scan(root)),
            Ok(enrich @ Command::Enrich { .. }) => pending.push_back(enrich),
            Ok(Command::Cancel) => {
                shared.cancel.store(true, Ordering::SeqCst);
                pending.clear();
                return Some(Interrupt::Cancel);
            }
            Ok(Command::Shutdown) => {
                shared.cancel.store(true, Ordering::SeqCst);
                return Some(Interrupt::Shutdown);
            }
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => {
                shared.cancel.store(true, Ordering::SeqCst);
                return Some(Interrupt::Disconnected);
            }
        }
    }
}

/// Incremental events are capped at half the queue so a slow UI can never
/// crowd out the terminal event that ends a scan. Progress is sampled, not sent
/// per file, so the UI sees recent counts instead of a stale backlog.
struct Events {
    tx: SyncSender<Event>,
    incremental_budget: usize,
}

impl Events {
    fn new(tx: SyncSender<Event>) -> Self {
        Self {
            tx,
            incremental_budget: EVENT_CAPACITY / 2,
        }
    }

    fn terminal(&self, event: Event) {
        let _ = self.tx.try_send(event);
    }

    fn incremental(&mut self, event: Event) {
        if self.incremental_budget == 0 {
            return;
        }
        match self.tx.try_send(event) {
            Ok(()) => self.incremental_budget -= 1,
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

struct Progress {
    found: usize,
    indexed: usize,
    last_sent: Option<(usize, usize)>,
}

impl Progress {
    fn new(found: usize) -> Self {
        Self {
            found,
            indexed: 0,
            last_sent: None,
        }
    }

    fn update(&mut self, indexed: usize) -> Option<Event> {
        self.indexed = indexed;
        let due = self
            .last_sent
            .is_none_or(|(_, sent)| indexed.saturating_sub(sent) >= PROGRESS_STEP);
        (due && self.last_sent != Some((self.found, self.indexed))).then(|| {
            self.last_sent = Some((self.found, self.indexed));
            Event::Progress {
                found: self.found,
                indexed,
            }
        })
    }

    fn flush(&mut self) -> Option<Event> {
        (self.last_sent != Some((self.found, self.indexed))).then(|| {
            self.last_sent = Some((self.found, self.indexed));
            Event::Progress {
                found: self.found,
                indexed: self.indexed,
            }
        })
    }
}

struct ResumeIndex {
    positions: BTreeMap<String, f64>,
    speeds: BTreeMap<String, f32>,
}

impl ResumeIndex {
    fn new(settings: &Settings) -> Self {
        Self {
            positions: settings
                .resume_positions
                .iter()
                .map(|(key, value)| (path_key(Path::new(key)), *value))
                .collect(),
            speeds: settings
                .resume_speeds
                .iter()
                .map(|(key, value)| (path_key(Path::new(key)), *value))
                .collect(),
        }
    }

    fn state_for(&self, path: &Path) -> Option<WatchState> {
        let key = path_key(path);
        let position = self.positions.get(&key).copied();
        let speed = self.speeds.get(&key).copied();
        if position.is_none() && speed.is_none() {
            return None;
        }
        Some(WatchState {
            position_seconds: position
                .filter(|value| value.is_finite() && *value >= 0.0)
                .unwrap_or(0.0),
            duration_seconds: None,
            playback_speed: speed
                .filter(|value| value.is_finite() && *value > 0.0)
                .unwrap_or(1.0) as f64,
            completed: false,
            // Legacy settings carry no playback time; zero keeps any DB state newer.
            last_played_at: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{ProbeError, ProbeErrorKind};
    use std::fs;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::mpsc::sync_channel;
    use std::time::{Duration, Instant};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        dir: PathBuf,
        root: PathBuf,
        db: PathBuf,
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "nova-library-worker-{label}-{}-{}",
                std::process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            let root = dir.join("media");
            fs::create_dir_all(&root).unwrap();
            let db = dir.join("library.sqlite3");
            Self { dir, root, db }
        }

        fn file(&self, name: &str) -> PathBuf {
            let path = self.root.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, b"not real media").unwrap();
            path
        }

        fn worker(&self, settings: &Settings) -> LibraryWorker {
            LibraryWorker::spawn(self.db.clone(), settings).unwrap()
        }

        fn enrich_worker(&self, prober: Arc<dyn Prober>) -> LibraryWorker {
            LibraryWorker::spawn_with_prober(self.db.clone(), &Settings::default(), prober).unwrap()
        }

        fn scan(&self, settings: &Settings) -> Vec<Event> {
            let mut worker = self.worker(settings);
            worker.send(Command::Scan(self.root.clone())).unwrap();
            let events = drain(worker.events(), |event| {
                matches!(event, Event::Finished { .. } | Event::Failed { .. })
            });
            worker.shutdown();
            events
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn drain(rx: &Receiver<Event>, done: impl Fn(&Event) -> bool) -> Vec<Event> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut events = Vec::new();
        while Instant::now() < deadline {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("event timeout");
            let finished = done(&event);
            events.push(event);
            if finished {
                return events;
            }
        }
        panic!("expected event did not arrive: {events:?}");
    }

    fn finished(events: &[Event]) -> &ScanStats {
        events
            .iter()
            .find_map(|event| match event {
                Event::Finished { stats } => Some(stats),
                _ => None,
            })
            .expect("Finished event")
    }

    fn indexed_paths(events: &[Event]) -> Vec<PathBuf> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::ItemIndexed { entry } => Some(entry.item.path.clone()),
                _ => None,
            })
            .collect()
    }

    fn settings_with(fixture: &Fixture, names: &[&str]) -> Settings {
        let mut settings = Settings::default();
        for (index, name) in names.iter().enumerate() {
            let key = fixture.root.join(name).to_string_lossy().into_owned();
            settings
                .resume_positions
                .insert(key.clone(), 10.0 + index as f64);
            settings.resume_speeds.insert(key, 1.25 + index as f32);
        }
        settings
    }

    fn open_db(fixture: &Fixture) -> LibraryDb {
        LibraryDb::open(&fixture.db).unwrap()
    }

    #[test]
    fn first_scan_indexes_in_scan_order_and_migrates_settings_once() {
        let fixture = Fixture::new("first");
        let second = fixture.file("B.Movie.2020.mkv");
        let first = fixture.file("A.Show.S01E02.mkv");
        let settings = settings_with(&fixture, &["A.Show.S01E02.mkv", "B.Movie.2020.mkv"]);

        let mut worker = fixture.worker(&settings);
        worker.send(Command::Scan(fixture.root.clone())).unwrap();
        let events = drain(worker.events(), |event| {
            matches!(event, Event::Finished { .. })
        });
        worker.shutdown();

        assert!(matches!(events.first(), Some(Event::Started)));
        assert_eq!(indexed_paths(&events), vec![first.clone(), second.clone()]);
        assert_eq!(
            *finished(&events),
            ScanStats {
                found: 2,
                indexed: 2,
                ..ScanStats::default()
            }
        );

        let db = open_db(&fixture);
        assert_eq!(db.sources().unwrap().len(), 1);
        assert_eq!(
            db.sources().unwrap()[0].path,
            fixture.root.to_string_lossy().into_owned()
        );
        let items = db.items().unwrap();
        assert_eq!(items.len(), 2);
        assert!(!db.is_item_missing(items[0].id).unwrap().unwrap());
        for (item, expected) in items.iter().zip([10.0, 11.0]) {
            let state = db.load_watch_state(item.id).unwrap().unwrap();
            assert_eq!(state.position_seconds, expected);
            assert_eq!(
                state.playback_speed,
                if expected == 10.0 { 1.25 } else { 2.25 }
            );
            assert_eq!(state.last_played_at, 0);
        }
    }

    #[test]
    fn rescan_is_idempotent_and_never_overwrites_newer_db_state() {
        let fixture = Fixture::new("rescan");
        fixture.file("Movie.2020.mkv");
        let settings = settings_with(&fixture, &["Movie.2020.mkv"]);
        fixture.scan(&settings);

        let db = open_db(&fixture);
        let item = db.items().unwrap().pop().unwrap();
        let newer = WatchState {
            position_seconds: 999.0,
            duration_seconds: Some(1000.0),
            playback_speed: 2.0,
            completed: false,
            last_played_at: 1_700_000_000,
        };
        db.save_watch_state(item.id, &newer).unwrap();
        drop(db);

        let events = fixture.scan(&settings);
        assert_eq!(finished(&events).indexed, 1);
        assert!(!events
            .iter()
            .any(|event| matches!(event, Event::Failed { .. })));

        let db = open_db(&fixture);
        assert_eq!(db.sources().unwrap().len(), 1);
        let items = db.items().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, item.id);
        assert_eq!(db.load_watch_state(item.id).unwrap(), Some(newer));
    }

    #[test]
    fn load_emits_local_metadata_watch_state_and_poster() {
        let fixture = Fixture::new("load");
        let media = fixture.file("Arrival.2016.mkv");
        let poster = fixture.root.join("poster.jpg");
        fs::write(&poster, b"image").unwrap();
        fixture.scan(&Settings::default());

        let db = open_db(&fixture);
        let item = db.items().unwrap().pop().unwrap();
        db.save_watch_state(
            item.id,
            &WatchState {
                position_seconds: 42.0,
                duration_seconds: Some(100.0),
                playback_speed: 1.0,
                completed: true,
                last_played_at: 1_700_000_000,
            },
        )
        .unwrap();
        drop(db);

        let mut worker = fixture.worker(&Settings::default());
        worker.send(Command::Load).unwrap();
        let events = drain(worker.events(), |event| matches!(event, Event::Snapshot(_)));
        worker.shutdown();
        let Event::Snapshot(entries) = &events[0] else {
            panic!("expected snapshot");
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].item.path, media);
        assert_eq!(entries[0].item.metadata.title.as_deref(), Some("Arrival"));
        assert!(entries[0].watched);
        assert_eq!(entries[0].last_played_at, Some(1_700_000_000));
        assert_eq!(entries[0].poster, Some(poster));
    }

    #[test]
    fn missing_file_is_flagged_instead_of_deleted() {
        let fixture = Fixture::new("missing");
        let gone = fixture.file("Gone.2020.mkv");
        let kept = fixture.file("Kept.2021.mkv");
        let settings = Settings::default();
        fixture.scan(&settings);

        fs::remove_file(&gone).unwrap();
        let events = fixture.scan(&settings);
        assert_eq!(
            *finished(&events),
            ScanStats {
                found: 1,
                indexed: 1,
                missing: 1,
                ..ScanStats::default()
            }
        );

        let db = open_db(&fixture);
        let items = db.items().unwrap();
        assert_eq!(items.len(), 2, "missing files must keep their rows");
        for item in &items {
            let path = PathBuf::from(&item.path);
            let missing = db.is_item_missing(item.id).unwrap().unwrap();
            assert_eq!(missing, path == gone, "{path:?}");
            assert!(!(path == kept && missing));
        }
    }

    #[test]
    fn cancel_stops_before_the_whole_root_is_indexed() {
        let fixture = Fixture::new("cancel");
        for index in 0..600 {
            fixture.file(&format!("clip-{index:03}.mkv"));
        }
        let mut worker = fixture.worker(&Settings::default());
        worker.send(Command::Scan(fixture.root.clone())).unwrap();
        let start = drain(worker.events(), |event| {
            matches!(event, Event::ItemIndexed { .. })
        });
        assert!(start.iter().any(|event| matches!(event, Event::Started)));
        worker.send(Command::Cancel).unwrap();
        let rest = drain(worker.events(), |event| matches!(event, Event::Cancelled));
        worker.shutdown();

        let all = start.into_iter().chain(rest).collect::<Vec<_>>();
        assert!(indexed_paths(&all).len() < 600);
        assert!(!all
            .iter()
            .any(|event| matches!(event, Event::Finished { .. })));
        assert!(open_db(&fixture).items().unwrap().len() < 600);
    }

    #[test]
    fn corrupt_nfo_keeps_the_playable_file_with_name_metadata() {
        let fixture = Fixture::new("corrupt");
        let media = fixture.file("Arrival.2016.mkv");
        fs::write(media.with_extension("nfo"), "<broken>").unwrap();

        let events = fixture.scan(&Settings::default());
        assert_eq!(
            *finished(&events),
            ScanStats {
                found: 1,
                indexed: 1,
                issues: 1,
                ..ScanStats::default()
            }
        );
        let db = open_db(&fixture);
        let item = db.items().unwrap().pop().unwrap();
        assert_eq!(item.title.as_deref(), Some("Arrival"));
        assert_eq!(item.kind, "movie");
    }

    #[test]
    fn folder_sidecars_are_attached_and_rescan_is_stable() {
        let fixture = Fixture::new("sidecars");
        let folder = fixture.root.join("Season 1");
        fs::create_dir_all(&folder).unwrap();
        let first = folder.join("Show.S01E01.mkv");
        let second = folder.join("Show.S01E02.mkv");
        fs::write(&first, b"not real media").unwrap();
        fs::write(&second, b"not real media").unwrap();
        fs::write(
            folder.join("tvshow.nfo"),
            "<tvshow><title>Show Title</title></tvshow>",
        )
        .unwrap();
        fs::write(
            folder.join("season.nfo"),
            "<season><seasonnumber>1</seasonnumber><plot>Season plot</plot></season>",
        )
        .unwrap();

        let context = library::load_sidecar_context(&folder);
        let item = item_for_path(&first, &context);
        assert_eq!(item.metadata.show_title.as_deref(), Some("Show Title"));
        assert_eq!(item.metadata.plot.as_deref(), Some("Season plot"));
        assert!(item.sidecars.show.is_some() && item.sidecars.season.is_some());

        let expected = ScanStats {
            found: 2,
            indexed: 2,
            ..ScanStats::default()
        };
        assert_eq!(*finished(&fixture.scan(&Settings::default())), expected);
        assert_eq!(*finished(&fixture.scan(&Settings::default())), expected);

        let db = open_db(&fixture);
        let items = db.items().unwrap();
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|item| item.kind == "episode"));
    }

    #[test]
    fn missing_root_reports_failed_without_finishing() {
        let fixture = Fixture::new("failed");
        let missing = fixture.dir.join("gone");
        let mut worker = fixture.worker(&Settings::default());
        worker.send(Command::Scan(missing.clone())).unwrap();
        let events = drain(worker.events(), |event| {
            matches!(event, Event::Failed { .. })
        });
        worker.shutdown();

        assert!(matches!(
            events.last(),
            Some(Event::Failed { message }) if message.contains("gone")
        ));
        assert!(!events
            .iter()
            .any(|event| matches!(event, Event::Finished { .. })));
        assert!(open_db(&fixture).items().unwrap().is_empty());
    }

    #[test]
    fn shutdown_joins_the_worker_and_closes_the_event_stream() {
        let fixture = Fixture::new("shutdown");
        let mut worker = fixture.worker(&Settings::default());
        worker.send(Command::Shutdown).unwrap();
        worker.shutdown();
        assert!(matches!(
            worker.events().try_recv(),
            Err(TryRecvError::Disconnected)
        ));
    }

    const PROBE_JSON: &str = r#"{
        "format": { "tags": { "TITLE": "Embedded Title", "GENRE": "Drama" } },
        "streams": [ { "codec_type": "video", "codec_name": "h264", "width": 640, "height": 360 } ]
    }"#;

    type ProbeBehavior = Box<dyn Fn(&Path, Duration) -> Result<String, ProbeError> + Send + Sync>;

    struct FakeProber {
        calls: Arc<Mutex<Vec<PathBuf>>>,
        active: Arc<AtomicUsize>,
        max_active: Arc<AtomicUsize>,
        behavior: ProbeBehavior,
    }

    impl FakeProber {
        fn new(
            behavior: impl Fn(&Path, Duration) -> Result<String, ProbeError> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                calls: Arc::new(Mutex::new(Vec::new())),
                active: Arc::new(AtomicUsize::new(0)),
                max_active: Arc::new(AtomicUsize::new(0)),
                behavior: Box::new(behavior),
            })
        }

        fn calls(&self) -> Vec<PathBuf> {
            self.calls.lock().unwrap().clone()
        }

        fn max_active(&self) -> usize {
            self.max_active.load(Ordering::SeqCst)
        }
    }

    impl Prober for FakeProber {
        fn probe_json(&self, path: &Path, timeout: Duration) -> Result<String, ProbeError> {
            let current = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            let _ = self
                .max_active
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |max| {
                    Some(max.max(current))
                });
            self.calls.lock().unwrap().push(path.to_path_buf());
            let result = (self.behavior)(path, timeout);
            self.active.fetch_sub(1, Ordering::SeqCst);
            result
        }
    }

    fn drain_enrich(worker: &LibraryWorker) -> Vec<Event> {
        drain(worker.events(), |event| {
            matches!(
                event,
                Event::EnrichFinished { .. } | Event::Failed { .. } | Event::Cancelled
            )
        })
    }

    fn enriched_paths(events: &[Event]) -> Vec<PathBuf> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::ItemEnriched { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn enrich_all_uses_every_indexed_item() {
        let fixture = Fixture::new("enrich-all");
        let first = fixture.file("First.2020.mkv");
        let second = fixture.file("Second.2021.mkv");
        fixture.scan(&Settings::default());
        let prober = FakeProber::new(|_, _| Ok(PROBE_JSON.to_owned()));
        let mut worker = fixture.enrich_worker(prober.clone());

        worker
            .send(Command::Enrich {
                paths: None,
                options: EnrichOptions::default(),
            })
            .unwrap();
        let events = drain_enrich(&worker);
        worker.shutdown();

        let mut enriched = enriched_paths(&events);
        enriched.sort();
        let mut expected = vec![first, second];
        expected.sort();
        assert_eq!(enriched, expected);
        assert_eq!(prober.calls().len(), 2);
    }

    #[test]
    fn enrich_success_persists_only_schema_fields_and_emits_full_item() {
        let fixture = Fixture::new("enrich-ok");
        let path = fixture.file("A.Show.S01E02.mkv");
        fixture.scan(&Settings::default());
        let prober = FakeProber::new(|_, _| Ok(PROBE_JSON.to_owned()));
        let mut worker = fixture.enrich_worker(prober.clone());

        worker
            .send(Command::Enrich {
                paths: Some(vec![path.clone(), path.clone()]),
                options: EnrichOptions::default(),
            })
            .unwrap();
        let events = drain_enrich(&worker);
        worker.shutdown();

        let item = events
            .iter()
            .find_map(|event| match event {
                Event::ItemEnriched { item, .. } => Some(item),
                _ => None,
            })
            .expect("ItemEnriched");
        assert_eq!(item.path, path);
        assert_eq!(item.metadata.title.as_deref(), Some("Embedded Title"));
        assert_eq!(item.metadata.genres, ["Drama"]);
        assert_eq!(enriched_paths(&events), vec![path.clone()]);
        assert!(matches!(
            events.last(),
            Some(Event::EnrichFinished {
                enriched: 1,
                failed: 0,
                ..
            })
        ));
        assert_eq!(prober.calls(), vec![path]);

        let db = open_db(&fixture);
        let items = db.items().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title.as_deref(), Some("Embedded Title"));
        assert_eq!(items[0].kind, "episode");
    }

    #[test]
    fn enrich_failure_is_counted_without_emitting_an_item() {
        let fixture = Fixture::new("enrich-fail");
        let path = fixture.file("Movie.2020.mkv");
        fixture.scan(&Settings::default());
        let prober = FakeProber::new(|_, _| {
            Err(ProbeError {
                kind: ProbeErrorKind::Io,
                message: "probe failed".into(),
            })
        });
        let mut worker = fixture.enrich_worker(prober.clone());

        worker
            .send(Command::Enrich {
                paths: Some(vec![path]),
                options: EnrichOptions::default(),
            })
            .unwrap();
        let events = drain_enrich(&worker);
        worker.shutdown();

        assert!(enriched_paths(&events).is_empty());
        assert!(matches!(
            events.last(),
            Some(Event::EnrichFinished {
                enriched: 0,
                failed: 1,
                timed_out: 0,
                ..
            })
        ));
    }

    #[test]
    fn enrich_timeout_uses_the_configured_per_file_deadline() {
        let fixture = Fixture::new("enrich-timeout");
        let path = fixture.file("Movie.2020.mkv");
        fixture.scan(&Settings::default());
        let per_file = Duration::from_millis(75);
        let prober = FakeProber::new(move |_, timeout| {
            assert_eq!(timeout, per_file, "per-file timeout must reach the prober");
            Err(ProbeError {
                kind: ProbeErrorKind::Timeout,
                message: "probe timed out".into(),
            })
        });
        let mut worker = fixture.enrich_worker(prober);

        worker
            .send(Command::Enrich {
                paths: Some(vec![path]),
                options: EnrichOptions {
                    workers: 1,
                    per_file,
                    budget: Duration::from_secs(5),
                },
            })
            .unwrap();
        let events = drain_enrich(&worker);
        worker.shutdown();

        assert!(matches!(
            events.last(),
            Some(Event::EnrichFinished {
                failed: 1,
                timed_out: 1,
                ..
            })
        ));
    }

    #[test]
    fn enrich_total_budget_stops_before_probing() {
        let fixture = Fixture::new("enrich-budget");
        let path = fixture.file("Movie.2020.mkv");
        fixture.scan(&Settings::default());
        let prober = FakeProber::new(|_, _| panic!("budget must stop the worker first"));
        let mut worker = fixture.enrich_worker(prober.clone());

        worker
            .send(Command::Enrich {
                paths: Some(vec![path]),
                options: EnrichOptions {
                    workers: 2,
                    per_file: Duration::from_secs(1),
                    budget: Duration::ZERO,
                },
            })
            .unwrap();
        let events = drain_enrich(&worker);
        worker.shutdown();

        assert!(prober.calls().is_empty());
        assert!(matches!(
            events.last(),
            Some(Event::EnrichFinished {
                enriched: 0,
                skipped: 1,
                ..
            })
        ));
    }

    #[test]
    fn enrich_cancel_stops_before_the_next_file() {
        let fixture = Fixture::new("enrich-cancel");
        let path = fixture.file("Movie.2020.mkv");
        fixture.scan(&Settings::default());
        let (entered_tx, entered_rx) = sync_channel(1);
        let (release_tx, release_rx) = sync_channel::<()>(1);
        let release = Arc::new(Mutex::new(release_rx));
        let prober = FakeProber::new(move |_, _| {
            let _ = entered_tx.send(());
            let _ = release.lock().unwrap().recv_timeout(Duration::from_secs(5));
            Ok(PROBE_JSON.to_owned())
        });
        let mut worker = fixture.enrich_worker(prober.clone());

        worker
            .send(Command::Enrich {
                paths: Some(vec![path]),
                options: EnrichOptions::default(),
            })
            .unwrap();
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("probe started");
        worker.send(Command::Cancel).unwrap();
        // Let the worker observe the cancel before the probe returns.
        std::thread::sleep(Duration::from_millis(50));
        let _ = release_tx.send(());
        let events = drain_enrich(&worker);
        worker.shutdown();

        assert!(
            enriched_paths(&events).is_empty(),
            "cancelled probe was emitted"
        );
        assert!(matches!(events.last(), Some(Event::Cancelled)));
        assert_eq!(prober.calls().len(), 1);
    }

    #[test]
    fn enrich_concurrency_is_bounded_to_two_workers() {
        let fixture = Fixture::new("enrich-concurrency");
        let mut paths = Vec::new();
        for index in 0..6 {
            paths.push(fixture.file(&format!("Movie{index}.2020.mkv")));
        }
        fixture.scan(&Settings::default());
        let prober = FakeProber::new(|_, _| {
            std::thread::sleep(Duration::from_millis(30));
            Ok(PROBE_JSON.to_owned())
        });
        let mut worker = fixture.enrich_worker(prober.clone());

        worker
            .send(Command::Enrich {
                paths: Some(paths),
                options: EnrichOptions {
                    workers: 8,
                    per_file: Duration::from_secs(1),
                    budget: Duration::from_secs(10),
                },
            })
            .unwrap();
        let events = drain_enrich(&worker);
        worker.shutdown();

        assert!(matches!(
            events.last(),
            Some(Event::EnrichFinished { enriched: 6, .. })
        ));
        assert!(
            (2..=2).contains(&prober.max_active()),
            "expected exactly two concurrent probes, got {}",
            prober.max_active()
        );
    }

    #[test]
    fn enrich_skips_unsupported_remote_and_missing_paths() {
        let fixture = Fixture::new("enrich-skip");
        let valid = fixture.file("Movie.2020.mkv");
        let playlist = fixture.root.join("list.m3u");
        fs::write(&playlist, b"Movie.2020.mkv\n").unwrap();
        let missing = fixture.root.join("Missing.mkv");
        let remote = PathBuf::from("http://example.test/movie.mkv");
        fixture.scan(&Settings::default());
        let prober = FakeProber::new(|_, _| Ok(PROBE_JSON.to_owned()));
        let mut worker = fixture.enrich_worker(prober.clone());

        worker
            .send(Command::Enrich {
                paths: Some(vec![valid.clone(), playlist, missing, remote]),
                options: EnrichOptions::default(),
            })
            .unwrap();
        let events = drain_enrich(&worker);
        worker.shutdown();

        assert_eq!(enriched_paths(&events), vec![valid.clone()]);
        assert!(matches!(
            events.last(),
            Some(Event::EnrichFinished {
                enriched: 1,
                skipped: 3,
                ..
            })
        ));
        assert_eq!(prober.calls(), vec![valid]);
    }

    #[test]
    fn enrich_twice_in_one_generation_reuses_the_first_result() {
        let fixture = Fixture::new("enrich-dedupe");
        let path = fixture.file("Movie.2020.mkv");
        fixture.scan(&Settings::default());
        let prober = FakeProber::new(|_, _| Ok(PROBE_JSON.to_owned()));
        let mut worker = fixture.enrich_worker(prober.clone());
        let command = || Command::Enrich {
            paths: Some(vec![path.clone()]),
            options: EnrichOptions::default(),
        };

        worker.send(command()).unwrap();
        let first = drain_enrich(&worker);
        worker.send(command()).unwrap();
        let second = drain_enrich(&worker);
        worker.shutdown();

        assert!(matches!(
            first.last(),
            Some(Event::EnrichFinished { enriched: 1, .. })
        ));
        assert!(matches!(
            second.last(),
            Some(Event::EnrichFinished { enriched: 0, .. })
        ));
        assert_eq!(prober.calls().len(), 1, "path must be probed only once");
    }

    #[test]
    fn rescan_discards_an_in_flight_enrichment() {
        let fixture = Fixture::new("enrich-stale");
        let path = fixture.file("A.Show.S01E02.mkv");
        fixture.scan(&Settings::default());
        let (entered_tx, entered_rx) = sync_channel(1);
        let (release_tx, release_rx) = sync_channel::<()>(1);
        let release = Arc::new(Mutex::new(release_rx));
        let prober = FakeProber::new(move |_, _| {
            let _ = entered_tx.send(());
            let _ = release.lock().unwrap().recv_timeout(Duration::from_secs(5));
            Ok(PROBE_JSON.to_owned())
        });
        let mut worker = fixture.enrich_worker(prober.clone());

        worker
            .send(Command::Enrich {
                paths: Some(vec![path]),
                options: EnrichOptions::default(),
            })
            .unwrap();
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("probe started");
        worker.send(Command::Scan(fixture.root.clone())).unwrap();
        // Let the worker bump the generation before the stale probe returns.
        std::thread::sleep(Duration::from_millis(50));
        let scan_events = drain(worker.events(), |event| {
            matches!(
                event,
                Event::Finished { .. } | Event::Failed { .. } | Event::Cancelled
            )
        });
        let _ = release_tx.send(());
        let mut leftovers = Vec::new();
        while let Ok(event) = worker.events().try_recv() {
            leftovers.push(event);
        }
        worker.shutdown();

        assert!(scan_events
            .iter()
            .any(|event| matches!(event, Event::Finished { .. })));
        assert!(!scan_events
            .iter()
            .chain(leftovers.iter())
            .any(|event| matches!(event, Event::ItemEnriched { .. })));
        assert_eq!(prober.calls().len(), 1);
        let db = open_db(&fixture);
        assert_ne!(
            db.items().unwrap()[0].title.as_deref(),
            Some("Embedded Title"),
            "stale probe must not overwrite a fresh scan"
        );
    }

    /// Enqueues an enrichment whose probe blocks, then sends `Shutdown` so the
    /// worker thread is stuck joining that probe until the gate is released.
    fn blocked_worker(fixture: &Fixture) -> (LibraryWorker, SyncSender<()>) {
        let path = fixture.file("Blocked.2020.mkv");
        fixture.scan(&Settings::default());
        let (entered_tx, entered_rx) = sync_channel(1);
        let (release_tx, release_rx) = sync_channel::<()>(1);
        let release = Arc::new(Mutex::new(release_rx));
        let prober = FakeProber::new(move |_, _| {
            let _ = entered_tx.send(());
            let _ = release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30));
            Ok(PROBE_JSON.to_owned())
        });
        let worker = fixture.enrich_worker(prober);
        worker
            .send(Command::Enrich {
                paths: Some(vec![path]),
                options: EnrichOptions::default(),
            })
            .unwrap();
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("probe started");
        worker.send(Command::Shutdown).unwrap();
        // Let the worker enter the blocking join before the shutdown call.
        std::thread::sleep(Duration::from_millis(50));
        (worker, release_tx)
    }

    #[test]
    fn shutdown_timeout_returns_promptly_for_a_blocked_worker() {
        let fixture = Fixture::new("shutdown-timeout");
        let (mut worker, release) = blocked_worker(&fixture);
        let begin = Instant::now();
        assert!(!worker.shutdown_timeout(Duration::from_millis(50)));
        assert!(begin.elapsed() < Duration::from_secs(1));
        let _ = release.send(());
        assert!(worker.shutdown_timeout(Duration::from_secs(2)));
    }

    #[test]
    fn shutdown_now_closes_the_command_channel() {
        let fixture = Fixture::new("shutdown-now");
        let mut worker = fixture.worker(&Settings::default());
        worker.shutdown_now();
        assert!(matches!(
            worker.send(Command::Load),
            Err(TrySendError::Disconnected(_))
        ));
    }

    #[test]
    fn explicit_shutdown_waits_for_a_blocked_worker() {
        let fixture = Fixture::new("shutdown-wait");
        let (mut worker, release) = blocked_worker(&fixture);
        let waiter = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            let _ = release.send(());
        });
        let begin = Instant::now();
        worker.shutdown();
        let elapsed = begin.elapsed();
        waiter.join().unwrap();
        assert!(
            elapsed >= Duration::from_millis(100),
            "shutdown did not wait: {elapsed:?}"
        );
        assert!(matches!(
            worker.events().try_recv(),
            Err(TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn drop_does_not_hang_on_a_blocked_worker() {
        let fixture = Fixture::new("shutdown-drop");
        let (worker, release) = blocked_worker(&fixture);
        let begin = Instant::now();
        drop(worker);
        assert!(begin.elapsed() < Duration::from_secs(1));
        // The detached probe finishes and exits once released.
        let _ = release.send(());
    }

    #[test]
    #[ignore = "requires a local FFmpeg installation"]
    fn live_ffprobe_enrichment_of_generated_media() {
        let fixture = Fixture::new("enrich-live");
        let media = fixture.root.join("tone.m4a");
        let status = std::process::Command::new(crate::probe::ffmpeg_path())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-c:a",
                "aac",
                "-y",
            ])
            .arg(&media)
            .status()
            .expect("ffmpeg must be installed for the ignored live test");
        assert!(status.success());
        fixture.scan(&Settings::default());

        let mut worker = fixture.worker(&Settings::default());
        worker
            .send(Command::Enrich {
                paths: Some(vec![media]),
                options: EnrichOptions::default(),
            })
            .unwrap();
        let events = drain_enrich(&worker);
        worker.shutdown();

        assert!(events
            .iter()
            .any(|event| matches!(event, Event::ItemEnriched { .. })));
        assert!(matches!(
            events.last(),
            Some(Event::EnrichFinished { enriched: 1, .. })
        ));
    }
}

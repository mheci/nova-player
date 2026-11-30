//! UI-free background library indexer.
//!
//! The worker thread owns the SQLite connection and all folder access. Callers
//! only send bounded commands and drain bounded events, so no GPUI, network or
//! provider code runs here. A scan never deletes an item: files missing from a
//! completed scan are flagged and keep their watch state.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError, TrySendError};
use std::thread::{self, JoinHandle};

use crate::diag;
use crate::library::{self, LibraryItem, LocalMetadata, MediaKind, SidecarContext};
use crate::library_db::{ItemInput, LibraryDb, SourceInput, WatchState};
use crate::library_scan;
use crate::player::path_key;
use crate::settings::Settings;

const COMMAND_CAPACITY: usize = 16;
const EVENT_CAPACITY: usize = 256;
const PROGRESS_STEP: usize = 8;

#[derive(Debug)]
pub enum Command {
    Scan(PathBuf),
    Cancel,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Started,
    Progress { found: usize, indexed: usize },
    ItemIndexed { path: PathBuf },
    Finished { stats: ScanStats },
    Failed { message: String },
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

/// ADR 0007 location of the single-owner library database.
pub fn db_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("nova-player").join("library.sqlite3")
}

/// Owns the indexer thread. Dropping it requests a shutdown and joins.
pub struct LibraryWorker {
    commands: SyncSender<Command>,
    events: Receiver<Event>,
    join: Option<JoinHandle<()>>,
}

impl LibraryWorker {
    pub fn spawn(db_path: PathBuf, settings: &Settings) -> std::io::Result<Self> {
        let (command_tx, command_rx) = sync_channel(COMMAND_CAPACITY);
        let (event_tx, event_rx) = sync_channel(EVENT_CAPACITY);
        let resume = ResumeIndex::new(settings);
        let join = thread::Builder::new()
            .name("nova-library-index".into())
            .spawn(move || run(db_path, resume, command_rx, Events::new(event_tx)))?;
        Ok(Self {
            commands: command_tx,
            events: event_rx,
            join: Some(join),
        })
    }

    /// Non-blocking so a full command queue never freezes the caller.
    pub fn send(&self, command: Command) -> Result<(), TrySendError<Command>> {
        self.commands.try_send(command)
    }

    pub fn events(&self) -> &Receiver<Event> {
        &self.events
    }

    pub fn try_recv(&self) -> Result<Event, TryRecvError> {
        self.events.try_recv()
    }

    pub fn shutdown(&mut self) {
        // Shutdown must get through even when the queue is full of scans.
        let _ = self.commands.send(Command::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for LibraryWorker {
    fn drop(&mut self) {
        self.shutdown();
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

fn run(db_path: PathBuf, resume: ResumeIndex, commands: Receiver<Command>, mut events: Events) {
    let db = match LibraryDb::open(&db_path) {
        Ok(db) => Some(db),
        Err(error) => {
            events.terminal(Event::Failed {
                message: format!("open library database: {error}"),
            });
            None
        }
    };
    let mut pending = VecDeque::new();

    loop {
        let command = match pending.pop_front() {
            Some(command) => Some(command),
            None => commands.recv().ok(),
        };
        let Some(command) = command else { break };
        match command {
            Command::Shutdown => break,
            // No scan is in flight here; a cancel only matters while indexing.
            Command::Cancel => {}
            Command::Scan(root) => {
                let outcome = match db.as_ref() {
                    Some(db) => scan_root(db, &resume, &root, &commands, &mut events, &mut pending),
                    None => ScanEnd::Failed("library database is unavailable".into()),
                };
                match outcome {
                    ScanEnd::Done(stats) => events.terminal(Event::Finished { stats }),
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
        }
    }
}

fn scan_root(
    db: &LibraryDb,
    resume: &ResumeIndex,
    root: &Path,
    commands: &Receiver<Command>,
    events: &mut Events,
    pending: &mut VecDeque<Command>,
) -> ScanEnd {
    events.terminal(Event::Started);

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

    if let Some(interrupt) = take_interrupt(commands, pending) {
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
    for path in &paths {
        if let Some(interrupt) = take_interrupt(commands, pending) {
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
        events.incremental(Event::ItemIndexed { path: path.clone() });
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
) -> Option<Interrupt> {
    loop {
        match commands.try_recv() {
            Ok(Command::Scan(root)) => pending.push_back(Command::Scan(root)),
            Ok(Command::Cancel) => return Some(Interrupt::Cancel),
            Ok(Command::Shutdown) => return Some(Interrupt::Shutdown),
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => return Some(Interrupt::Disconnected),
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
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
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
                Event::ItemIndexed { path } => Some(path.clone()),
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
}

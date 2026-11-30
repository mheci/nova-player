//! UI-free planning and batch extraction of chapter and filmstrip thumbnails.
//!
//! Planning is pure apart from one metadata read for the source mtime, so the
//! same chapters always produce the same requests and cache keys. Extraction
//! goes through [`ThumbnailPlanner`]; the production adapter wraps
//! [`ThumbnailService`], while callers can supply a fake in tests. All errors
//! are sanitized before they leave this module: no source path, URL or ffmpeg
//! stderr is ever included.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::probe::ChapterInfo;
use crate::subtitle_service::CancellationToken;
use crate::thumbnail_service::{
    canonical_source, ThumbnailError, ThumbnailErrorKind, ThumbnailKey, ThumbnailOptions,
    ThumbnailRequest, ThumbnailService,
};

/// One millisecond before the next chapter or media end. Chapter markers must
/// never sample a frame that belongs to the following chapter.
const BOUNDARY_GUARD_SECS: f64 = 0.001;
const MAX_CONCURRENCY: usize = 2;

/// Planning limits and the fixed offset into each chapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChapterThumbnailConfig {
    pub offset: Duration,
    /// Hard cap on planned requests, chapters and filmstrip combined.
    pub max_count: usize,
    pub filmstrip_count: usize,
    pub concurrency: usize,
}

impl Default for ChapterThumbnailConfig {
    fn default() -> Self {
        Self {
            offset: Duration::from_millis(500),
            max_count: 200,
            filmstrip_count: 12,
            concurrency: 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbnailKind {
    Chapter,
    Filmstrip,
}

/// One extractable frame. `key` is the deterministic cache identity derived
/// from the canonical source path, its mtime, the timestamp and the size/format
/// bucket in `options`.
#[derive(Debug, Clone)]
pub struct ThumbnailTask {
    pub source: PathBuf,
    pub timestamp: f64,
    pub options: ThumbnailOptions,
    pub key: ThumbnailKey,
    pub kind: ThumbnailKind,
    pub chapter: Option<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct ThumbnailPlan {
    pub tasks: Vec<ThumbnailTask>,
}

/// Safe, static error detail. `kind` retains the underlying category so callers
/// can distinguish a missing ffmpeg from a timeout without parsing text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChapterThumbnailError {
    pub kind: ThumbnailErrorKind,
    pub message: &'static str,
}

impl ChapterThumbnailError {
    fn cancelled() -> Self {
        Self {
            kind: ThumbnailErrorKind::Cancelled,
            message: "thumbnail batch was cancelled",
        }
    }

    fn unavailable() -> Self {
        Self {
            kind: ThumbnailErrorKind::Io,
            message: "media file is unavailable",
        }
    }
}

impl fmt::Display for ChapterThumbnailError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for ChapterThumbnailError {}

/// Map a service failure to a fixed message. The service already keeps paths
/// out of its errors; this second step prevents a fake or future adapter from
/// leaking one through `message`.
fn safe_error(error: &ThumbnailError) -> ChapterThumbnailError {
    let message = match error.kind {
        ThumbnailErrorKind::Dependency => {
            "ffmpeg was not found; install FFmpeg, set NOVA_FFMPEG, or place ffmpeg beside Nova"
        }
        ThumbnailErrorKind::Timeout => "thumbnail extraction timed out",
        ThumbnailErrorKind::Unsupported => "this media cannot be thumbnailed",
        ThumbnailErrorKind::Decode => "ffmpeg could not decode a thumbnail frame",
        ThumbnailErrorKind::Io => "thumbnail file could not be read or written",
        ThumbnailErrorKind::Busy => "the thumbnail queue is full; retry shortly",
        ThumbnailErrorKind::Cancelled => "thumbnail request was cancelled",
    };
    ChapterThumbnailError {
        kind: error.kind,
        message,
    }
}

fn is_transient(kind: ThumbnailErrorKind) -> bool {
    matches!(
        kind,
        ThumbnailErrorKind::Busy | ThumbnailErrorKind::Timeout | ThumbnailErrorKind::Io
    )
}

/// Plan chapters and a bounded filmstrip for one local media file.
pub fn plan_chapter_thumbnails(
    path: &Path,
    duration: f64,
    chapters: &[ChapterInfo],
    config: &ChapterThumbnailConfig,
) -> Result<ThumbnailPlan, ChapterThumbnailError> {
    plan_with_options(
        path,
        duration,
        chapters,
        config,
        ThumbnailOptions::default(),
    )
}

/// Same as [`plan_chapter_thumbnails`] with explicit thumbnail bounds, so
/// keys match a service configured with non-default options.
pub fn plan_with_options(
    path: &Path,
    duration: f64,
    chapters: &[ChapterInfo],
    config: &ChapterThumbnailConfig,
    options: ThumbnailOptions,
) -> Result<ThumbnailPlan, ChapterThumbnailError> {
    let metadata = fs::metadata(path).map_err(|_| ChapterThumbnailError::unavailable())?;
    if !metadata.is_file() {
        return Err(ChapterThumbnailError::unavailable());
    }
    Ok(plan_with_modified(
        path,
        metadata.modified().unwrap_or(UNIX_EPOCH),
        duration,
        chapters,
        config,
        options,
    ))
}

/// Pure planner for callers that already know the source mtime (e.g. a library
/// scan). No filesystem or network access.
pub fn plan_with_modified(
    path: &Path,
    modified: SystemTime,
    duration: f64,
    chapters: &[ChapterInfo],
    config: &ChapterThumbnailConfig,
    options: ThumbnailOptions,
) -> ThumbnailPlan {
    let source = canonical_source(path);
    let mut ordered: Vec<&ChapterInfo> = chapters
        .iter()
        .filter(|chapter| valid_chapter(chapter))
        .collect();
    ordered.sort_by(|left, right| left.start.total_cmp(&right.start));

    let span = if duration.is_finite() && duration > 0.0 {
        duration
    } else {
        ordered
            .iter()
            .fold(0.0_f64, |latest, chapter| latest.max(chapter.end))
    };
    let offset = config.offset.as_secs_f64();
    let mut sink = TaskSink {
        tasks: Vec::with_capacity(config.max_count),
        seen: HashSet::new(),
        config,
        source: &source,
        modified,
        options,
    };

    for (position, chapter) in ordered.iter().enumerate() {
        if sink.tasks.len() >= config.max_count.max(1) {
            break;
        }
        let mut limit = chapter.end;
        if let Some(next) = ordered.get(position + 1) {
            limit = limit.min(next.start);
        }
        if span > 0.0 {
            limit = limit.min(span);
        }
        let lower = chapter.start.max(0.0);
        if limit - BOUNDARY_GUARD_SECS <= lower {
            continue;
        }
        let timestamp = (lower + offset).min(limit - BOUNDARY_GUARD_SECS);
        sink.push(ThumbnailKind::Chapter, Some(position), timestamp);
    }

    if span > 0.0 && config.filmstrip_count > 0 {
        for step in 0..config.filmstrip_count {
            if sink.tasks.len() >= config.max_count.max(1) {
                break;
            }
            let timestamp = (span * (step + 1) as f64 / (config.filmstrip_count + 1) as f64)
                .min(span - BOUNDARY_GUARD_SECS);
            sink.push(ThumbnailKind::Filmstrip, None, timestamp);
        }
    }
    ThumbnailPlan { tasks: sink.tasks }
}

fn valid_chapter(chapter: &ChapterInfo) -> bool {
    chapter.start.is_finite()
        && chapter.end.is_finite()
        && chapter.start >= 0.0
        && chapter.end > chapter.start
}

struct TaskSink<'a> {
    tasks: Vec<ThumbnailTask>,
    seen: HashSet<i64>,
    config: &'a ChapterThumbnailConfig,
    source: &'a Path,
    modified: SystemTime,
    options: ThumbnailOptions,
}

impl TaskSink<'_> {
    fn push(&mut self, kind: ThumbnailKind, chapter: Option<usize>, timestamp: f64) {
        if self.tasks.len() >= self.config.max_count.max(1)
            || !timestamp.is_finite()
            || timestamp < 0.0
        {
            return;
        }
        // Centiseconds mirror ThumbnailKey's timestamp precision, so duplicates
        // cannot create two requests for the same cache entry.
        let quantized = (timestamp * 100.0).round() as i64;
        if !self.seen.insert(quantized) {
            return;
        }
        self.tasks.push(ThumbnailTask {
            source: self.source.to_owned(),
            timestamp,
            key: ThumbnailKey::new(self.source, self.modified, timestamp, &self.options),
            options: self.options,
            kind,
            chapter,
        });
    }
}

/// Extraction boundary for planned frames. Implementations must return safe
/// errors and check `cancel` between attempts when they can.
pub trait ThumbnailPlanner: Send + Sync {
    fn extract(
        &self,
        task: &ThumbnailTask,
        cancel: &CancellationToken,
    ) -> Result<PathBuf, ChapterThumbnailError>;
}

/// Production adapter: one planned frame becomes one service request.
pub struct ServiceThumbnailPlanner {
    service: ThumbnailService,
}

impl ServiceThumbnailPlanner {
    pub fn new(service: ThumbnailService) -> Self {
        Self { service }
    }
}

impl ThumbnailPlanner for ServiceThumbnailPlanner {
    fn extract(
        &self,
        task: &ThumbnailTask,
        _cancel: &CancellationToken,
    ) -> Result<PathBuf, ChapterThumbnailError> {
        let request = ThumbnailRequest::at(&task.source, task.timestamp).with_options(task.options);
        self.service
            .request(request)
            .map_err(|error| safe_error(&error))?
            .wait()
            .map_err(|error| safe_error(&error))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChapterThumbnailEvent {
    Started {
        total: usize,
    },
    Progress {
        completed: usize,
        failed: usize,
        total: usize,
    },
    Cancelled,
    Finished {
        completed: usize,
        failed: usize,
        total: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChapterThumbnailOutcome {
    pub index: usize,
    pub key: ThumbnailKey,
    pub result: Result<PathBuf, ChapterThumbnailError>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChapterThumbnailReport {
    pub completed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub cancelled: bool,
    pub outcomes: Vec<ChapterThumbnailOutcome>,
}

// shortcut: cancellation skips queued work but does not kill an in-flight
// extraction; add a cancel-aware ticket adapter if that becomes necessary.
/// Runs a plan with bounded concurrency, one retry for transient failures and
/// cooperative cancellation between requests.
pub struct ChapterThumbnailBatch {
    planner: Arc<dyn ThumbnailPlanner>,
    config: ChapterThumbnailConfig,
    cancel: CancellationToken,
    events: Mutex<Vec<ChapterThumbnailEvent>>,
}

impl ChapterThumbnailBatch {
    pub fn new(planner: Arc<dyn ThumbnailPlanner>) -> Self {
        Self::with_config(planner, ChapterThumbnailConfig::default())
    }

    pub fn with_config(planner: Arc<dyn ThumbnailPlanner>, config: ChapterThumbnailConfig) -> Self {
        Self {
            planner,
            config,
            cancel: CancellationToken::default(),
            events: Mutex::new(Vec::new()),
        }
    }

    /// Wraps the real thumbnail service; all other callers can inject a fake.
    pub fn with_service(service: ThumbnailService) -> Self {
        Self::new(Arc::new(ServiceThumbnailPlanner::new(service)))
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub fn take_events(&self) -> Vec<ChapterThumbnailEvent> {
        std::mem::take(
            &mut self
                .events
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    pub fn run(&self, plan: &ThumbnailPlan) -> ChapterThumbnailReport {
        let total = plan.tasks.len();
        let completed = AtomicUsize::new(0);
        let failed = AtomicUsize::new(0);
        let next = AtomicUsize::new(0);
        let outcomes: Mutex<Vec<ChapterThumbnailOutcome>> = Mutex::new(Vec::new());
        self.emit(ChapterThumbnailEvent::Started { total });

        std::thread::scope(|scope| {
            for _ in 0..self.config.concurrency.clamp(1, MAX_CONCURRENCY) {
                let completed = &completed;
                let failed = &failed;
                let next = &next;
                let outcomes = &outcomes;
                scope.spawn(move || loop {
                    if self.cancel.is_cancelled() {
                        break;
                    }
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= total {
                        break;
                    }
                    let task = &plan.tasks[index];
                    let result = self.extract_with_retry(task);
                    let cancelled = result
                        .as_ref()
                        .is_err_and(|error| error.kind == ThumbnailErrorKind::Cancelled);
                    match &result {
                        Ok(_) => {
                            completed.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(_) if !cancelled => {
                            failed.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(_) => {}
                    }
                    outcomes
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .push(ChapterThumbnailOutcome {
                            index,
                            key: task.key.clone(),
                            result,
                        });
                    self.emit(ChapterThumbnailEvent::Progress {
                        completed: completed.load(Ordering::Relaxed),
                        failed: failed.load(Ordering::Relaxed),
                        total,
                    });
                });
            }
        });

        let completed = completed.into_inner();
        let failed = failed.into_inner();
        let cancelled = self.cancel.is_cancelled();
        if cancelled {
            self.emit(ChapterThumbnailEvent::Cancelled);
        }
        self.emit(ChapterThumbnailEvent::Finished {
            completed,
            failed,
            total,
        });
        let mut outcomes = outcomes
            .into_inner()
            .unwrap_or_else(|error| error.into_inner());
        outcomes.sort_by_key(|outcome| outcome.index);
        ChapterThumbnailReport {
            completed,
            failed,
            skipped: total.saturating_sub(completed + failed),
            cancelled,
            outcomes,
        }
    }

    fn emit(&self, event: ChapterThumbnailEvent) {
        self.events
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(event);
    }

    fn extract_with_retry(&self, task: &ThumbnailTask) -> Result<PathBuf, ChapterThumbnailError> {
        let mut retried = false;
        loop {
            if self.cancel.is_cancelled() {
                return Err(ChapterThumbnailError::cancelled());
            }
            match self.planner.extract(task, &self.cancel) {
                Ok(path) => return Ok(path),
                Err(error) => {
                    if retried
                        || !is_transient(error.kind)
                        || error.kind == ThumbnailErrorKind::Cancelled
                        || self.cancel.is_cancelled()
                    {
                        return Err(error);
                    }
                    retried = true;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
    use std::thread;
    use std::time::Instant;

    fn chapter(start: f64, end: f64) -> ChapterInfo {
        ChapterInfo {
            start,
            end,
            ..ChapterInfo::default()
        }
    }

    fn plan(chapters: Vec<ChapterInfo>, duration: f64) -> ThumbnailPlan {
        plan_with_modified(
            Path::new(r"C:\library\movie.mp4"),
            UNIX_EPOCH + Duration::from_secs(1234),
            duration,
            &chapters,
            &ChapterThumbnailConfig {
                filmstrip_count: 0,
                ..ChapterThumbnailConfig::default()
            },
            ThumbnailOptions::default(),
        )
    }

    fn filmstrip_plan(duration: f64) -> ThumbnailPlan {
        plan_with_modified(
            Path::new(r"C:\library\movie.mp4"),
            UNIX_EPOCH + Duration::from_secs(1234),
            duration,
            &[],
            &ChapterThumbnailConfig::default(),
            ThumbnailOptions::default(),
        )
    }

    #[derive(Default)]
    struct FakePlanner {
        calls: AtomicUsize,
        outcomes: Mutex<VecDeque<Result<PathBuf, ChapterThumbnailError>>>,
        active: AtomicUsize,
        peak: AtomicUsize,
    }

    impl FakePlanner {
        fn scripted(results: Vec<Result<PathBuf, ChapterThumbnailError>>) -> Self {
            Self {
                outcomes: Mutex::new(results.into_iter().collect::<VecDeque<_>>()),
                ..Self::default()
            }
        }
    }

    impl ThumbnailPlanner for FakePlanner {
        fn extract(
            &self,
            _task: &ThumbnailTask,
            _cancel: &CancellationToken,
        ) -> Result<PathBuf, ChapterThumbnailError> {
            let current = self.active.fetch_add(1, Ordering::Relaxed) + 1;
            self.peak.fetch_max(current, Ordering::Relaxed);
            self.calls.fetch_add(1, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(2));
            self.active.fetch_sub(1, Ordering::Relaxed);
            match self.outcomes.lock().unwrap().pop_front() {
                Some(Err(error)) => Err(error),
                Some(Ok(path)) => Ok(path),
                None => Ok(PathBuf::from(r"C:\cache\frame.png")),
            }
        }
    }

    struct BlockingPlanner {
        started: SyncSender<()>,
        release: Mutex<Receiver<()>>,
    }

    impl ThumbnailPlanner for BlockingPlanner {
        fn extract(
            &self,
            _task: &ThumbnailTask,
            _cancel: &CancellationToken,
        ) -> Result<PathBuf, ChapterThumbnailError> {
            let _ = self.started.send(());
            let _ = self
                .release
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .recv();
            Ok(PathBuf::from(r"C:\cache\frame.png"))
        }
    }

    fn error(kind: ThumbnailErrorKind) -> ChapterThumbnailError {
        ChapterThumbnailError {
            kind,
            message: "never exposed",
        }
    }

    #[test]
    fn plans_one_thumbnail_per_chapter_clamped_before_next_chapter_and_end() {
        let plan = plan(
            vec![
                chapter(0.0, 10.0),
                chapter(10.0, 30.0),
                chapter(10.2, 20.0), // early next start clamps the previous frame
                chapter(30.0, 30.0004), // too short to hold a frame
                chapter(31.0, 40.0), // clamped by the media duration
            ],
            35.0,
        );
        let times: Vec<f64> = plan.tasks.iter().map(|task| task.timestamp).collect();
        assert_eq!(times.len(), 4);
        assert!((times[0] - 0.5).abs() < 1e-9);
        assert!((times[1] - 10.199).abs() < 1e-3);
        assert!((times[2] - 10.7).abs() < 1e-9);
        assert!((times[3] - 31.5).abs() < 1e-9);
        assert!(plan
            .tasks
            .iter()
            .all(|task| task.kind == ThumbnailKind::Chapter));
        assert_eq!(
            plan.tasks
                .iter()
                .map(|task| task.chapter)
                .collect::<Vec<_>>(),
            vec![Some(0), Some(1), Some(2), Some(4)]
        );
    }

    #[test]
    fn dedupes_identical_timestamps_and_caps_the_plan() {
        let chapters = (0..250)
            .map(|index| chapter(index as f64, index as f64 + 1.0))
            .collect::<Vec<_>>();
        let config = ChapterThumbnailConfig {
            max_count: 200,
            filmstrip_count: 12,
            ..ChapterThumbnailConfig::default()
        };
        let plan = plan_with_modified(
            Path::new("movie.mp4"),
            UNIX_EPOCH,
            250.0,
            &chapters,
            &config,
            ThumbnailOptions::default(),
        );
        assert_eq!(plan.tasks.len(), 200);

        let overlapping = plan_with_modified(
            Path::new("movie.mp4"),
            UNIX_EPOCH,
            10.0,
            &[chapter(0.0, 10.0), chapter(0.0, 9.0), chapter(0.0, 3.0)],
            &ChapterThumbnailConfig {
                filmstrip_count: 0,
                ..ChapterThumbnailConfig::default()
            },
            ThumbnailOptions::default(),
        );
        assert_eq!(overlapping.tasks.len(), 1);
    }

    #[test]
    fn filmstrip_is_bounded_evenly_spaced_and_inside_the_media() {
        let plan = filmstrip_plan(100.0);
        assert_eq!(plan.tasks.len(), 12);
        let times: Vec<f64> = plan.tasks.iter().map(|task| task.timestamp).collect();
        assert!(times.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(times[0] > 0.0 && *times.last().unwrap() < 100.0);
        assert!(plan.tasks.iter().all(|task| task.chapter.is_none()));
    }

    #[test]
    fn keys_are_deterministic_and_separate_path_mtime_timestamp_and_bucket() {
        let path = Path::new(r"C:\library\movie.mp4");
        let chapters = [chapter(0.0, 10.0)];
        let config = ChapterThumbnailConfig {
            filmstrip_count: 0,
            ..ChapterThumbnailConfig::default()
        };
        let modified = UNIX_EPOCH + Duration::from_secs(1234);
        let first = plan_with_modified(
            path,
            modified,
            10.0,
            &chapters,
            &config,
            ThumbnailOptions::default(),
        );
        let second = plan_with_modified(
            path,
            modified,
            10.0,
            &chapters,
            &config,
            ThumbnailOptions::default(),
        );
        assert_eq!(first.tasks[0].key, second.tasks[0].key);
        assert_eq!(first.tasks[0].key.as_str().len(), 32);

        let newer = plan_with_modified(
            path,
            modified + Duration::from_secs(1),
            10.0,
            &chapters,
            &config,
            ThumbnailOptions::default(),
        );
        assert_ne!(first.tasks[0].key, newer.tasks[0].key);

        let other = plan_with_modified(
            Path::new("other.mp4"),
            modified,
            10.0,
            &chapters,
            &config,
            ThumbnailOptions::default(),
        );
        assert_ne!(first.tasks[0].key, other.tasks[0].key);

        let bucket = plan_with_modified(
            path,
            modified,
            10.0,
            &chapters,
            &config,
            ThumbnailOptions {
                max_dimension: 160,
                ..ThumbnailOptions::default()
            },
        );
        assert_ne!(first.tasks[0].key, bucket.tasks[0].key);
    }

    #[test]
    fn empty_invalid_and_missing_sources_are_handled_safely() {
        let empty = filmstrip_plan(0.0);
        assert!(empty.tasks.is_empty());

        let invalid = plan(
            vec![
                chapter(0.0, 0.0),
                chapter(5.0, 3.0),
                chapter(f64::NAN, 10.0),
                chapter(-2.0, 10.0),
            ],
            100.0,
        );
        assert!(invalid.tasks.is_empty());

        let error = plan_chapter_thumbnails(
            Path::new(r"C:\library\missing.mp4"),
            10.0,
            &[chapter(0.0, 10.0)],
            &ChapterThumbnailConfig::default(),
        )
        .unwrap_err();
        assert_eq!(error.kind, ThumbnailErrorKind::Io);
        assert!(!error.message.contains("missing.mp4"));
    }

    #[test]
    fn progress_events_cover_the_batch_and_cancel_skips_pending_work() {
        let plan = plan(
            (0..6)
                .map(|index| chapter(index as f64 * 2.0, index as f64 * 2.0 + 1.0))
                .collect(),
            100.0,
        );
        let (started, started_rx) = sync_channel(1);
        let (release, release_rx) = sync_channel(1);
        let planner = BlockingPlanner {
            started,
            release: Mutex::new(release_rx),
        };
        let batch = Arc::new(ChapterThumbnailBatch::with_config(
            Arc::new(planner),
            ChapterThumbnailConfig {
                concurrency: 1,
                filmstrip_count: 0,
                ..ChapterThumbnailConfig::default()
            },
        ));
        let token = batch.cancel_token();
        let runner = {
            let batch = batch.clone();
            thread::spawn(move || batch.run(&plan))
        };
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        token.cancel();
        release.send(()).unwrap();
        let report = runner.join().unwrap();

        assert_eq!(report.outcomes.len(), 1);
        assert_eq!(report.completed, 1);
        assert_eq!(report.skipped, 5);
        assert!(report.cancelled);
        let events = batch.take_events();
        assert!(matches!(
            events.first(),
            Some(ChapterThumbnailEvent::Started { total: 6 })
        ));
        assert!(events
            .iter()
            .any(|event| matches!(event, ChapterThumbnailEvent::Cancelled)));
        assert!(matches!(
            events.last(),
            Some(ChapterThumbnailEvent::Finished { .. })
        ));
    }

    #[test]
    fn cancel_from_inside_a_request_is_not_counted_as_failure() {
        let plan = plan(vec![chapter(0.0, 10.0), chapter(10.0, 20.0)], 20.0);
        let token = CancellationToken::default();
        let planner = CancellingPlanner {
            token: token.clone(),
        };
        let batch = ChapterThumbnailBatch::with_config(
            Arc::new(planner),
            ChapterThumbnailConfig {
                concurrency: 1,
                filmstrip_count: 0,
                ..ChapterThumbnailConfig::default()
            },
        );
        let report = batch.run(&plan);
        assert_eq!(report.completed, 0);
        assert_eq!(report.failed, 0);
        assert_eq!(report.skipped, 2);
    }

    struct CancellingPlanner {
        token: CancellationToken,
    }

    impl ThumbnailPlanner for CancellingPlanner {
        fn extract(
            &self,
            _task: &ThumbnailTask,
            _cancel: &CancellationToken,
        ) -> Result<PathBuf, ChapterThumbnailError> {
            self.token.cancel();
            Err(error(ThumbnailErrorKind::Cancelled))
        }
    }

    #[test]
    fn retries_a_transient_failure_once_but_not_a_permanent_one() {
        let plan = plan(vec![chapter(0.0, 10.0)], 10.0);
        let fake = Arc::new(FakePlanner::scripted(vec![
            Err(error(ThumbnailErrorKind::Timeout)),
            Ok(PathBuf::from(r"C:\cache\frame.png")),
        ]));
        let batch = ChapterThumbnailBatch::with_config(
            fake.clone(),
            ChapterThumbnailConfig {
                concurrency: 1,
                filmstrip_count: 0,
                ..ChapterThumbnailConfig::default()
            },
        );
        let report = batch.run(&plan);
        assert_eq!(report.completed, 1);
        assert_eq!(report.failed, 0);
        assert_eq!(fake.calls.load(Ordering::Relaxed), 2);

        let permanent = Arc::new(FakePlanner::scripted(vec![Err(error(
            ThumbnailErrorKind::Decode,
        ))]));
        let batch = ChapterThumbnailBatch::with_config(
            permanent.clone(),
            ChapterThumbnailConfig {
                concurrency: 1,
                filmstrip_count: 0,
                ..ChapterThumbnailConfig::default()
            },
        );
        let report = batch.run(&plan);
        assert_eq!(report.failed, 1);
        assert_eq!(permanent.calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            report.outcomes[0].result.as_ref().unwrap_err().kind,
            ThumbnailErrorKind::Decode
        );
    }

    #[test]
    fn concurrency_never_exceeds_two() {
        let plan = plan(
            (0..10)
                .map(|index| chapter(index as f64 * 3.0, index as f64 * 3.0 + 1.0))
                .collect(),
            100.0,
        );
        let fake = Arc::new(FakePlanner::default());
        let batch = ChapterThumbnailBatch::with_config(
            fake.clone(),
            ChapterThumbnailConfig {
                concurrency: 8,
                filmstrip_count: 0,
                ..ChapterThumbnailConfig::default()
            },
        );
        let started = Instant::now();
        let report = batch.run(&plan);
        assert_eq!(report.completed, 10);
        assert!(fake.peak.load(Ordering::Relaxed) <= 2);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn safe_errors_never_carry_paths() {
        for kind in [
            ThumbnailErrorKind::Dependency,
            ThumbnailErrorKind::Timeout,
            ThumbnailErrorKind::Unsupported,
            ThumbnailErrorKind::Decode,
            ThumbnailErrorKind::Io,
            ThumbnailErrorKind::Busy,
            ThumbnailErrorKind::Cancelled,
        ] {
            let mapped = safe_error(&ThumbnailError {
                kind,
                message: r"C:\secret\movie.mp4".into(),
            });
            assert!(!mapped.message.contains("movie.mp4"));
            assert_eq!(mapped.kind, kind);
        }
    }
}

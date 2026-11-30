//! UI-free orchestration of online subtitle search and download.
//!
//! One worker thread owns a bounded FIFO of commands and reports events. The
//! service never sees an API key: [`KeyPresenceSource`] answers only whether a
//! key exists, [`SubtitleSource`] owns the client and its key, and
//! [`SubtitleStore`] supplies local sidecars for deduplication. Failures carry
//! fixed classes, never provider text, URLs or response bodies.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::provider_config::{KeyPresence, KeyPresenceSource};
use crate::subtitle_provider::{
    DownloadedSubtitle, SearchQuery, SubtitleProviderClient, SubtitleProviderError, SubtitleResult,
    SubtitleTransport,
};
use crate::subtitle_search::{self, SubtitleFormat};

/// Credential Manager target the presence source is asked about.
pub const CREDENTIAL_TARGET: &str = "nova-player/opensubtitles";
/// Default bound on queued, not-yet-started requests.
pub const DEFAULT_QUEUE_CAPACITY: usize = 8;

/// Identity of one submitted request. Cancelling it invalidates queued and
/// in-flight work; late provider results are discarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RequestToken(u64);

/// The only facts about a stored key this service can observe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueError {
    QueueFull,
    Shutdown,
}

impl fmt::Display for EnqueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::QueueFull => "subtitle request queue is full",
            Self::Shutdown => "subtitle search service has shut down",
        })
    }
}

impl std::error::Error for EnqueueError {}

/// Fixed, display-safe failure categories. No variant carries a key, URL,
/// response body, path or transport text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureClass {
    KeyMissing,
    RateLimited {
        retry_after_ms: Option<u64>,
    },
    Auth,
    NotFound,
    Unavailable,
    Invalid,
    /// Cached file exists and the caller did not request an overwrite.
    Exists,
    Cache,
}

impl fmt::Display for FailureClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::KeyMissing => "OpenSubtitles API key is missing or invalid",
            Self::RateLimited { .. } => "OpenSubtitles rate limit exceeded; retry later",
            Self::Auth => "OpenSubtitles rejected the API key",
            Self::NotFound => "OpenSubtitles subtitle was not found",
            Self::Unavailable => "OpenSubtitles is temporarily unavailable",
            Self::Invalid => "OpenSubtitles returned unusable data",
            Self::Exists => "subtitle is already cached; enable overwrite to replace it",
            Self::Cache => "could not cache the downloaded subtitle",
        })
    }
}

impl std::error::Error for FailureClass {}

fn map_provider_error(error: &SubtitleProviderError) -> FailureClass {
    match error {
        SubtitleProviderError::RateLimited { retry_after } => FailureClass::RateLimited {
            retry_after_ms: retry_after.map(|delay| delay.as_millis().min(u64::MAX as u128) as u64),
        },
        SubtitleProviderError::Unauthorized => FailureClass::Auth,
        SubtitleProviderError::NotFound => FailureClass::NotFound,
        SubtitleProviderError::Timeout
        | SubtitleProviderError::Transport
        | SubtitleProviderError::Server { .. }
        | SubtitleProviderError::UnexpectedStatus { .. }
        | SubtitleProviderError::RedirectBlocked
        | SubtitleProviderError::BodyTooLarge { .. } => FailureClass::Unavailable,
        SubtitleProviderError::CacheWrite | SubtitleProviderError::HashRead => FailureClass::Cache,
        SubtitleProviderError::InvalidApiKey
        | SubtitleProviderError::InvalidUserAgent
        | SubtitleProviderError::InvalidQuery
        | SubtitleProviderError::InvalidLanguage
        | SubtitleProviderError::InvalidFileId
        | SubtitleProviderError::UrlTooLong { .. }
        | SubtitleProviderError::InvalidJson
        | SubtitleProviderError::InvalidLink
        | SubtitleProviderError::UnsupportedCompression(_)
        | SubtitleProviderError::InvalidSubtitle => FailureClass::Invalid,
    }
}

/// Provider boundary. The implementation owns its key internally; this trait
/// never exposes it or a URL, and reports typed provider errors only.
pub trait SubtitleSource: Send + Sync {
    fn search(&self, query: &SearchQuery) -> Result<Vec<SubtitleResult>, SubtitleProviderError>;

    fn download(
        &self,
        candidate: &SubtitleResult,
        cache_dir: &Path,
    ) -> Result<DownloadedSubtitle, SubtitleProviderError>;
}

/// Production adapter around the login-free client. Its `Debug` redacts the key.
#[derive(Debug)]
pub struct ProviderSubtitleSource {
    client: SubtitleProviderClient,
}

impl ProviderSubtitleSource {
    pub fn new(
        api_key: impl Into<String>,
        user_agent: impl Into<String>,
    ) -> Result<Self, SubtitleProviderError> {
        Ok(Self {
            client: SubtitleProviderClient::new(api_key, user_agent)?,
        })
    }

    pub fn with_transport(
        api_key: impl Into<String>,
        user_agent: impl Into<String>,
        transport: impl SubtitleTransport + 'static,
    ) -> Result<Self, SubtitleProviderError> {
        Ok(Self {
            client: SubtitleProviderClient::with_transport(api_key, user_agent, transport)?,
        })
    }
}

impl SubtitleSource for ProviderSubtitleSource {
    fn search(&self, query: &SearchQuery) -> Result<Vec<SubtitleResult>, SubtitleProviderError> {
        self.client.search(query)
    }

    fn download(
        &self,
        candidate: &SubtitleResult,
        cache_dir: &Path,
    ) -> Result<DownloadedSubtitle, SubtitleProviderError> {
        self.client.download(candidate, cache_dir)
    }
}

/// A local sidecar reduced to the only facts used for deduplication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalSidecar {
    pub language: Option<String>,
    pub forced: bool,
}

impl LocalSidecar {
    pub fn new(language: Option<impl Into<String>>, forced: bool) -> Self {
        Self {
            language: language.map(Into::into),
            forced,
        }
    }
}

/// Snapshot boundary for sidecars already present beside the media.
pub trait SubtitleStore: Send + Sync {
    fn local_sidecars(&self) -> Vec<LocalSidecar>;
}

/// Convenience store for callers that know there are no local sidecars.
#[derive(Debug, Default, Clone, Copy)]
pub struct EmptyStore;

impl SubtitleStore for EmptyStore {
    fn local_sidecars(&self) -> Vec<LocalSidecar> {
        Vec::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressStage {
    Searching,
    Downloading,
    Writing,
    Done,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SubtitleSearchEvent {
    SearchResults {
        token: RequestToken,
        results: Vec<SubtitleResult>,
    },
    Downloaded {
        token: RequestToken,
        path: PathBuf,
        language: String,
        format: SubtitleFormat,
    },
    Failed {
        token: RequestToken,
        class: FailureClass,
    },
    Progress {
        token: RequestToken,
        stage: ProgressStage,
    },
}

impl SubtitleSearchEvent {
    pub fn token(&self) -> RequestToken {
        match self {
            Self::SearchResults { token, .. }
            | Self::Downloaded { token, .. }
            | Self::Failed { token, .. }
            | Self::Progress { token, .. } => *token,
        }
    }

    /// True for the terminal event of a request.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::SearchResults { .. } | Self::Downloaded { .. } | Self::Failed { .. }
        )
    }
}

/// Knobs for tests and deployments. Pacing is off by default: the provider
/// already backs off on 429/5xx and surfaces the final 429 as a failure class.
#[derive(Debug, Clone, Copy)]
pub struct SubtitleSearchOptions {
    pub queue_capacity: usize,
    pub min_interval: Duration,
}

impl Default for SubtitleSearchOptions {
    fn default() -> Self {
        Self {
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            min_interval: Duration::ZERO,
        }
    }
}

#[derive(Default)]
struct CoordinatorState {
    active: HashSet<RequestToken>,
    seq: u64,
}

#[derive(Default)]
struct Coordinator {
    state: Mutex<CoordinatorState>,
}

impl Coordinator {
    fn issue(&self) -> RequestToken {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.seq += 1;
        let token = RequestToken(state.seq);
        state.active.insert(token);
        token
    }

    fn is_current(&self, token: RequestToken) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .contains(&token)
    }

    fn invalidate(&self, token: RequestToken) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .remove(&token);
    }
}

enum Command {
    Search {
        token: RequestToken,
        query: SearchQuery,
    },
    Download {
        token: RequestToken,
        candidate: SubtitleResult,
        overwrite: bool,
    },
    Cancel {
        token: RequestToken,
    },
    Shutdown,
}

struct RateLimiter {
    interval: Duration,
    next: Instant,
}

impl RateLimiter {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            next: Instant::now(),
        }
    }

    fn wait(&mut self) {
        if self.interval.is_zero() {
            return;
        }
        let now = Instant::now();
        if self.next > now {
            thread::sleep(self.next - now);
        }
        self.next = Instant::now() + self.interval;
    }
}

struct WorkerCtx {
    presence: Arc<dyn KeyPresenceSource>,
    source: Arc<dyn SubtitleSource>,
    store: Arc<dyn SubtitleStore>,
    cache_dir: PathBuf,
    events: mpsc::Sender<SubtitleSearchEvent>,
    coordinator: Arc<Coordinator>,
    limiter: RateLimiter,
}

impl WorkerCtx {
    fn emit(&self, event: SubtitleSearchEvent) {
        let _ = self.events.send(event);
    }

    fn progress(&self, token: RequestToken, stage: ProgressStage) {
        self.emit(SubtitleSearchEvent::Progress { token, stage });
    }

    fn fail(&self, token: RequestToken, class: FailureClass) {
        self.emit(SubtitleSearchEvent::Failed { token, class });
    }

    fn has_key(&self) -> bool {
        self.presence.presence(CREDENTIAL_TARGET) == KeyPresence::Configured
    }
}

fn run(mut ctx: WorkerCtx, commands: Receiver<Command>) {
    loop {
        match commands.recv() {
            Ok(Command::Search { token, query }) => process_search(&mut ctx, token, query),
            Ok(Command::Download {
                token,
                candidate,
                overwrite,
            }) => process_download(&mut ctx, token, candidate, overwrite),
            Ok(Command::Cancel { token }) => ctx.coordinator.invalidate(token),
            Ok(Command::Shutdown) | Err(_) => break,
        }
    }
}

fn process_search(ctx: &mut WorkerCtx, token: RequestToken, query: SearchQuery) {
    if !ctx.coordinator.is_current(token) {
        return;
    }
    if !ctx.has_key() {
        ctx.fail(token, FailureClass::KeyMissing);
        ctx.coordinator.invalidate(token);
        return;
    }
    ctx.progress(token, ProgressStage::Searching);
    ctx.limiter.wait();
    let results = match ctx.source.search(&query) {
        Ok(results) => results,
        Err(error) => {
            if ctx.coordinator.is_current(token) {
                ctx.fail(token, map_provider_error(&error));
            }
            ctx.coordinator.invalidate(token);
            return;
        }
    };
    if !ctx.coordinator.is_current(token) {
        ctx.coordinator.invalidate(token);
        return;
    }
    let local = ctx.store.local_sidecars();
    let results = rank_and_dedupe(results, &query.language, &local);
    ctx.emit(SubtitleSearchEvent::SearchResults { token, results });
    ctx.progress(token, ProgressStage::Done);
    ctx.coordinator.invalidate(token);
}

fn process_download(
    ctx: &mut WorkerCtx,
    token: RequestToken,
    candidate: SubtitleResult,
    overwrite: bool,
) {
    if !ctx.coordinator.is_current(token) {
        return;
    }
    if !ctx.has_key() {
        ctx.fail(token, FailureClass::KeyMissing);
        ctx.coordinator.invalidate(token);
        return;
    }
    if !overwrite && cache_exists(&ctx.cache_dir, candidate.file_id) {
        ctx.fail(token, FailureClass::Exists);
        ctx.coordinator.invalidate(token);
        return;
    }
    ctx.progress(token, ProgressStage::Downloading);
    ctx.limiter.wait();
    let downloaded = match ctx.source.download(&candidate, &ctx.cache_dir) {
        Ok(downloaded) => downloaded,
        Err(error) => {
            if ctx.coordinator.is_current(token) {
                ctx.fail(token, map_provider_error(&error));
            }
            ctx.coordinator.invalidate(token);
            return;
        }
    };
    if !ctx.coordinator.is_current(token) {
        ctx.coordinator.invalidate(token);
        return;
    }
    if !downloaded.path.starts_with(&ctx.cache_dir) {
        ctx.fail(token, FailureClass::Invalid);
        ctx.coordinator.invalidate(token);
        return;
    }
    ctx.progress(token, ProgressStage::Writing);
    ctx.emit(SubtitleSearchEvent::Downloaded {
        token,
        path: downloaded.path,
        language: downloaded.language,
        format: downloaded.format,
    });
    ctx.progress(token, ProgressStage::Done);
    ctx.coordinator.invalidate(token);
}

/// Owns the worker and hands out tokens. `Drop` shuts the worker down.
pub struct SubtitleSearchService {
    commands: Option<SyncSender<Command>>,
    coordinator: Arc<Coordinator>,
    events: Receiver<SubtitleSearchEvent>,
    worker: Option<JoinHandle<()>>,
}

impl SubtitleSearchService {
    pub fn new(
        presence: Arc<dyn KeyPresenceSource>,
        source: Arc<dyn SubtitleSource>,
        store: Arc<dyn SubtitleStore>,
        cache_dir: impl Into<PathBuf>,
    ) -> Self {
        Self::with_options(
            presence,
            source,
            store,
            cache_dir,
            SubtitleSearchOptions::default(),
        )
    }

    pub fn with_options(
        presence: Arc<dyn KeyPresenceSource>,
        source: Arc<dyn SubtitleSource>,
        store: Arc<dyn SubtitleStore>,
        cache_dir: impl Into<PathBuf>,
        options: SubtitleSearchOptions,
    ) -> Self {
        let (command_tx, command_rx) = sync_channel(options.queue_capacity.max(1));
        let (event_tx, event_rx) = mpsc::channel();
        let coordinator = Arc::new(Coordinator::default());
        let ctx = WorkerCtx {
            presence,
            source,
            store,
            cache_dir: cache_dir.into(),
            events: event_tx,
            coordinator: Arc::clone(&coordinator),
            limiter: RateLimiter::new(options.min_interval),
        };
        let worker = thread::Builder::new()
            .name("nova-subtitle-search".into())
            .spawn(move || run(ctx, command_rx))
            .expect("spawn subtitle search worker");
        Self {
            commands: Some(command_tx),
            coordinator,
            events: event_rx,
            worker: Some(worker),
        }
    }

    /// Queue a search. The returned token identifies its results and cancel.
    pub fn search(&self, query: SearchQuery) -> Result<RequestToken, EnqueueError> {
        let token = self.coordinator.issue();
        let sender = self.commands.as_ref().ok_or(EnqueueError::Shutdown)?;
        match sender.try_send(Command::Search { token, query }) {
            Ok(()) => Ok(token),
            Err(TrySendError::Full(_)) => {
                self.coordinator.invalidate(token);
                Err(EnqueueError::QueueFull)
            }
            Err(TrySendError::Disconnected(_)) => {
                self.coordinator.invalidate(token);
                Err(EnqueueError::Shutdown)
            }
        }
    }

    /// Queue a download into the caller's cache directory. Existing files are
    /// kept unless `overwrite` is true.
    pub fn download(
        &self,
        candidate: SubtitleResult,
        overwrite: bool,
    ) -> Result<RequestToken, EnqueueError> {
        let token = self.coordinator.issue();
        let sender = self.commands.as_ref().ok_or(EnqueueError::Shutdown)?;
        match sender.try_send(Command::Download {
            token,
            candidate,
            overwrite,
        }) {
            Ok(()) => Ok(token),
            Err(TrySendError::Full(_)) => {
                self.coordinator.invalidate(token);
                Err(EnqueueError::QueueFull)
            }
            Err(TrySendError::Disconnected(_)) => {
                self.coordinator.invalidate(token);
                Err(EnqueueError::Shutdown)
            }
        }
    }

    /// Invalidate queued or in-flight work immediately. Late results are
    /// discarded without a terminal event.
    pub fn cancel(&self, token: RequestToken) {
        self.coordinator.invalidate(token);
        if let Some(sender) = self.commands.as_ref() {
            let _ = sender.try_send(Command::Cancel { token });
        }
    }

    pub fn recv(&self) -> Result<SubtitleSearchEvent, mpsc::RecvError> {
        self.events.recv()
    }

    pub fn try_recv(&self) -> Result<SubtitleSearchEvent, mpsc::TryRecvError> {
        self.events.try_recv()
    }

    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<SubtitleSearchEvent, mpsc::RecvTimeoutError> {
        self.events.recv_timeout(timeout)
    }

    /// Stop accepting work and join the worker. Idempotent.
    pub fn shutdown(&mut self) {
        if let Some(sender) = self.commands.take() {
            let _ = sender.send(Command::Shutdown);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for SubtitleSearchService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn canonical_language(value: &str) -> String {
    subtitle_search::parse_name(value)
        .language
        .unwrap_or_else(|| value.trim().to_ascii_lowercase())
}

/// Drop duplicates against local sidecars (language + forced) and among
/// themselves, then sort exact language first and by sensible defaults.
fn rank_and_dedupe(
    mut results: Vec<SubtitleResult>,
    language: &str,
    local: &[LocalSidecar],
) -> Vec<SubtitleResult> {
    let wanted = canonical_language(language);
    let present: HashSet<(String, bool)> = local
        .iter()
        .map(|sidecar| {
            (
                canonical_language(sidecar.language.as_deref().unwrap_or_default()),
                sidecar.forced,
            )
        })
        .collect();
    results.retain(|result| {
        let forced = subtitle_search::parse_name(&result.file_name).forced;
        !present.contains(&(canonical_language(&result.language), forced))
    });
    results.sort_by_key(|result| rank_result(result, &wanted));
    let mut seen: HashSet<(String, bool)> = HashSet::new();
    results.retain(|result| {
        let forced = subtitle_search::parse_name(&result.file_name).forced;
        seen.insert((canonical_language(&result.language), forced))
    });
    results
}

fn rank_result(result: &SubtitleResult, wanted: &str) -> (u8, u8, u64, u64, u64) {
    let exact = u8::from(canonical_language(&result.language) != wanted);
    let hash_match = u8::from(!result.moviehash_match);
    let rating = result
        .rating
        .map(|value| ((10.0 - value.clamp(0.0, 10.0)) * 1000.0) as u64)
        .unwrap_or(u64::MAX);
    (
        exact,
        hash_match,
        rating,
        u64::MAX - result.downloads,
        result.file_id,
    )
}

/// The provider derives the exact cached name from a server-supplied file
/// name only after downloading, so guard on the file-id prefix.
fn cache_exists(dir: &Path, file_id: u64) -> bool {
    let prefix = format!("{file_id}-");
    fs::read_dir(dir).ok().is_some_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
    })
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::mpsc as std_mpsc;

    use super::*;
    use crate::provider_config::KeyPresence;
    use crate::subtitle_provider::{HttpRequest, HttpResponse};
    use crate::subtitle_search::TextEncoding;

    const SECRET: &str = "os-key-secret-that-must-not-leak";
    const USER_AGENT: &str = "NovaPlayer test agent";
    const SRT: &[u8] = b"1\n00:00:01,000 --> 00:00:02,000\nHello\n";

    type SearchReply = Result<Vec<SubtitleResult>, SubtitleProviderError>;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "nova-sub-service-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Clone, Copy)]
    struct FakePresence(KeyPresence);

    impl KeyPresenceSource for FakePresence {
        fn presence(&self, target: &str) -> KeyPresence {
            assert_eq!(target, CREDENTIAL_TARGET);
            self.0
        }
    }

    #[derive(Default)]
    struct FakeSource {
        searches: Arc<Mutex<VecDeque<SearchReply>>>,
        downloads: Arc<Mutex<VecDeque<Result<(), SubtitleProviderError>>>>,
        search_calls: Arc<AtomicUsize>,
        download_calls: Arc<AtomicUsize>,
    }

    impl FakeSource {
        fn with_results(results: Vec<SubtitleResult>) -> Self {
            let source = Self::default();
            source.searches.lock().unwrap().push_back(Ok(results));
            source
        }

        fn failing(error: SubtitleProviderError) -> Self {
            let source = Self::default();
            source.searches.lock().unwrap().push_back(Err(error));
            source
        }
    }

    impl SubtitleSource for FakeSource {
        fn search(
            &self,
            _query: &SearchQuery,
        ) -> Result<Vec<SubtitleResult>, SubtitleProviderError> {
            self.search_calls.fetch_add(1, Ordering::Relaxed);
            match self.searches.lock().unwrap().pop_front() {
                Some(result) => result,
                None => Ok(Vec::new()),
            }
        }

        fn download(
            &self,
            candidate: &SubtitleResult,
            cache_dir: &Path,
        ) -> Result<DownloadedSubtitle, SubtitleProviderError> {
            self.download_calls.fetch_add(1, Ordering::Relaxed);
            match self.downloads.lock().unwrap().pop_front() {
                Some(Err(error)) => Err(error),
                _ => {
                    fs::create_dir_all(cache_dir).map_err(|_| SubtitleProviderError::CacheWrite)?;
                    let path = cache_dir.join(format!(
                        "{}-{}.{}",
                        candidate.file_id,
                        candidate.language,
                        candidate.format.extension()
                    ));
                    fs::write(&path, SRT).map_err(|_| SubtitleProviderError::CacheWrite)?;
                    Ok(DownloadedSubtitle {
                        path,
                        file_id: candidate.file_id,
                        language: candidate.language.clone(),
                        format: candidate.format,
                        encoding: TextEncoding::Utf8,
                    })
                }
            }
        }
    }

    struct BlockingSource {
        release: Arc<Mutex<Option<std_mpsc::Receiver<()>>>>,
        calls: Arc<AtomicUsize>,
    }

    impl SubtitleSource for BlockingSource {
        fn search(
            &self,
            _query: &SearchQuery,
        ) -> Result<Vec<SubtitleResult>, SubtitleProviderError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let receiver = self.release.lock().unwrap().take();
            if let Some(receiver) = receiver {
                let _ = receiver.recv();
            }
            Ok(vec![result(7, "eng", 5.0, false, 1, "movie.eng.srt")])
        }

        fn download(
            &self,
            _candidate: &SubtitleResult,
            _cache_dir: &Path,
        ) -> Result<DownloadedSubtitle, SubtitleProviderError> {
            unreachable!("blocking source is only used for searches")
        }
    }

    #[derive(Default)]
    struct FakeStore(Arc<Mutex<Vec<LocalSidecar>>>);

    impl SubtitleStore for FakeStore {
        fn local_sidecars(&self) -> Vec<LocalSidecar> {
            self.0.lock().unwrap().clone()
        }
    }

    #[derive(Default, Clone)]
    struct FakeTransport {
        responses: Arc<Mutex<VecDeque<HttpResponse>>>,
        requests: Arc<Mutex<Vec<HttpRequest>>>,
    }

    impl FakeTransport {
        fn with(responses: Vec<HttpResponse>) -> Self {
            Self {
                responses: Arc::new(Mutex::new(VecDeque::from(responses))),
                requests: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl SubtitleTransport for FakeTransport {
        fn send(&self, request: &HttpRequest) -> Result<HttpResponse, SubtitleProviderError> {
            self.requests.lock().unwrap().push(request.clone());
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .ok_or(SubtitleProviderError::Transport)
        }
    }

    fn result(
        file_id: u64,
        language: &str,
        rating: f32,
        hash_match: bool,
        downloads: u64,
        file_name: &str,
    ) -> SubtitleResult {
        SubtitleResult {
            file_id,
            language: language.to_owned(),
            format: SubtitleFormat::Srt,
            rating: Some(rating),
            downloads,
            file_name: file_name.to_owned(),
            moviehash_match: hash_match,
        }
    }

    fn query() -> SearchQuery {
        SearchQuery {
            filename: "The Matrix.mkv".to_owned(),
            language: "English".to_owned(),
            ..SearchQuery::default()
        }
    }

    fn service(
        presence: KeyPresence,
        source: Arc<dyn SubtitleSource>,
        store: Arc<dyn SubtitleStore>,
        cache_dir: &Path,
    ) -> SubtitleSearchService {
        SubtitleSearchService::with_options(
            Arc::new(FakePresence(presence)),
            source,
            store,
            cache_dir,
            SubtitleSearchOptions {
                queue_capacity: 8,
                min_interval: Duration::ZERO,
            },
        )
    }

    fn wait_for(
        service: &SubtitleSearchService,
        mut predicate: impl FnMut(&SubtitleSearchEvent) -> bool,
    ) -> SubtitleSearchEvent {
        loop {
            let event = service
                .recv_timeout(Duration::from_secs(3))
                .expect("event within timeout");
            if predicate(&event) {
                return event;
            }
        }
    }

    fn is_terminal(event: &SubtitleSearchEvent) -> bool {
        event.is_terminal()
    }

    fn wait_until(calls: &AtomicUsize, target: usize) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while calls.load(Ordering::Relaxed) < target {
            assert!(
                Instant::now() < deadline,
                "worker did not pick up the request"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn search_success_ranks_and_dedupes_results() {
        let dir = TempDir::new("rank");
        let source = FakeSource::with_results(vec![
            result(1, "eng", 5.0, false, 1, "movie.eng.srt"),
            result(2, "fra", 9.0, true, 100, "movie.fra.srt"),
            result(3, "eng", 3.0, false, 50, "movie.eng.srt"),
            result(4, "eng", 8.0, false, 200, "movie.eng.forced.srt"),
            result(5, "eng", 4.0, true, 300, "movie.eng.srt"),
            result(6, "spa", 10.0, true, 400, "movie.spa.srt"),
        ]);
        let store = FakeStore(Arc::new(Mutex::new(vec![LocalSidecar::new(
            Some("fra"),
            false,
        )])));
        let service = service(
            KeyPresence::Configured,
            Arc::new(source),
            Arc::new(store),
            dir.path(),
        );
        let token = service.search(query()).unwrap();
        let event = wait_for(&service, |event| {
            matches!(event, SubtitleSearchEvent::SearchResults { .. })
        });
        assert_eq!(event.token(), token);
        let SubtitleSearchEvent::SearchResults { results, .. } = event else {
            unreachable!()
        };
        let ids: Vec<u64> = results.iter().map(|item| item.file_id).collect();
        assert_eq!(ids, vec![5, 4, 6]);
    }

    #[test]
    fn empty_search_reports_empty_results() {
        let dir = TempDir::new("empty");
        let service = service(
            KeyPresence::Configured,
            Arc::new(FakeSource::default()),
            Arc::new(FakeStore::default()),
            dir.path(),
        );
        service.search(query()).unwrap();
        let event = wait_for(&service, |event| {
            matches!(event, SubtitleSearchEvent::SearchResults { .. })
        });
        let SubtitleSearchEvent::SearchResults { results, .. } = event else {
            unreachable!()
        };
        assert!(results.is_empty());
    }

    #[test]
    fn search_error_is_mapped_to_a_safe_class() {
        let dir = TempDir::new("error");
        let service = service(
            KeyPresence::Configured,
            Arc::new(FakeSource::failing(SubtitleProviderError::Unauthorized)),
            Arc::new(FakeStore::default()),
            dir.path(),
        );
        service.search(query()).unwrap();
        let event = wait_for(&service, SubtitleSearchEvent::is_terminal);
        let SubtitleSearchEvent::Failed { class, .. } = event else {
            panic!("expected failure: {event:?}")
        };
        assert_eq!(class, FailureClass::Auth);
        assert!(!class.to_string().contains(SECRET));
    }

    #[test]
    fn missing_key_blocks_the_provider() {
        let dir = TempDir::new("key");
        let source = FakeSource::with_results(vec![result(1, "eng", 5.0, false, 1, "a.srt")]);
        let calls = Arc::clone(&source.search_calls);
        let service = service(
            KeyPresence::Missing,
            Arc::new(source),
            Arc::new(FakeStore::default()),
            dir.path(),
        );
        service.search(query()).unwrap();
        let event = wait_for(&service, SubtitleSearchEvent::is_terminal);
        let SubtitleSearchEvent::Failed { class, .. } = event else {
            panic!("expected failure: {event:?}")
        };
        assert_eq!(class, FailureClass::KeyMissing);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn download_never_overwrites_without_the_flag() {
        let dir = TempDir::new("download");
        let candidate = result(42, "eng", 9.0, true, 10, "movie.eng.srt");
        let existing = dir.path().join("42-eng.srt");
        fs::write(&existing, b"old").unwrap();
        let source = FakeSource::default();
        let calls = Arc::clone(&source.download_calls);
        let service = service(
            KeyPresence::Configured,
            Arc::new(source),
            Arc::new(FakeStore::default()),
            dir.path(),
        );

        service.download(candidate.clone(), false).unwrap();
        let event = wait_for(&service, SubtitleSearchEvent::is_terminal);
        let SubtitleSearchEvent::Failed { class, .. } = event else {
            panic!("expected failure: {event:?}")
        };
        assert_eq!(class, FailureClass::Exists);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_eq!(fs::read(&existing).unwrap(), b"old");

        let token = service.download(candidate, true).unwrap();
        let event = wait_for(&service, |event| {
            matches!(event, SubtitleSearchEvent::Downloaded { .. })
        });
        assert_eq!(event.token(), token);
        let SubtitleSearchEvent::Downloaded {
            path,
            language,
            format,
            ..
        } = event
        else {
            unreachable!()
        };
        assert_eq!(path, existing);
        assert_eq!(language, "eng");
        assert_eq!(format, SubtitleFormat::Srt);
        assert_eq!(fs::read(&path).unwrap(), SRT);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn cancel_suppresses_stale_results() {
        let dir = TempDir::new("cancel");
        let (release_tx, release_rx) = std_mpsc::channel();
        let source = BlockingSource {
            release: Arc::new(Mutex::new(Some(release_rx))),
            calls: Arc::new(AtomicUsize::new(0)),
        };
        let calls = Arc::clone(&source.calls);
        let service = service(
            KeyPresence::Configured,
            Arc::new(source),
            Arc::new(FakeStore::default()),
            dir.path(),
        );

        let stale = service.search(query()).unwrap();
        wait_until(&calls, 1);
        service.cancel(stale);
        release_tx.send(()).unwrap();
        thread::sleep(Duration::from_millis(150));
        while let Ok(event) = service.try_recv() {
            assert!(!is_terminal(&event), "stale event surfaced: {event:?}");
        }

        let current = service.search(query()).unwrap();
        let event = wait_for(&service, |event| {
            matches!(event, SubtitleSearchEvent::SearchResults { .. })
        });
        assert_eq!(event.token(), current);
        let SubtitleSearchEvent::SearchResults { results, .. } = event else {
            unreachable!()
        };
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn queue_is_bounded() {
        let dir = TempDir::new("queue");
        let (release_tx, release_rx) = std_mpsc::channel();
        let source = BlockingSource {
            release: Arc::new(Mutex::new(Some(release_rx))),
            calls: Arc::new(AtomicUsize::new(0)),
        };
        let calls = Arc::clone(&source.calls);
        let service = SubtitleSearchService::with_options(
            Arc::new(FakePresence(KeyPresence::Configured)),
            Arc::new(source),
            Arc::new(FakeStore::default()),
            dir.path(),
            SubtitleSearchOptions {
                queue_capacity: 1,
                min_interval: Duration::ZERO,
            },
        );
        let first = service.search(query()).unwrap();
        wait_until(&calls, 1);
        let second = service.search(query()).unwrap();
        assert_eq!(service.search(query()), Err(EnqueueError::QueueFull));
        service.cancel(first);
        service.cancel(second);
        release_tx.send(()).unwrap();
        thread::sleep(Duration::from_millis(150));
        while let Ok(event) = service.try_recv() {
            assert!(!is_terminal(&event), "cancelled event surfaced: {event:?}");
        }
    }

    #[test]
    fn rate_limited_429_is_reported_without_exposing_the_key() {
        let dir = TempDir::new("429");
        let retry = HttpResponse {
            status: 429,
            headers: vec![("retry-after".to_owned(), "0".to_owned())],
            body: SECRET.as_bytes().to_vec(),
        };
        let transport = FakeTransport::with(vec![retry.clone(), retry.clone(), retry]);
        let requests = Arc::clone(&transport.requests);
        let source = ProviderSubtitleSource::with_transport(SECRET, USER_AGENT, transport).unwrap();
        assert!(!format!("{source:?}").contains(SECRET));
        let service = service(
            KeyPresence::Configured,
            Arc::new(source),
            Arc::new(FakeStore::default()),
            dir.path(),
        );
        service.search(query()).unwrap();
        let event = wait_for(&service, SubtitleSearchEvent::is_terminal);
        let SubtitleSearchEvent::Failed { class, .. } = event else {
            panic!("expected failure: {event:?}")
        };
        assert_eq!(
            class,
            FailureClass::RateLimited {
                retry_after_ms: Some(0)
            }
        );
        assert!(!class.to_string().contains(SECRET));
        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), 3);
        for request in sent.iter() {
            assert!(!format!("{request:?}").contains(SECRET));
            assert!(request.headers.get("api-key").is_some());
        }
    }

    #[test]
    fn shutdown_is_idempotent_and_rejects_new_work() {
        let dir = TempDir::new("shutdown");
        let mut service = service(
            KeyPresence::Configured,
            Arc::new(FakeSource::default()),
            Arc::new(FakeStore::default()),
            dir.path(),
        );
        service.search(query()).unwrap();
        let _ = wait_for(&service, |event| {
            matches!(event, SubtitleSearchEvent::SearchResults { .. })
        });
        service.shutdown();
        service.shutdown();
        assert_eq!(service.search(query()), Err(EnqueueError::Shutdown));
        assert_eq!(
            service.download(result(1, "eng", 1.0, false, 0, "a.srt"), false),
            Err(EnqueueError::Shutdown)
        );
    }
}

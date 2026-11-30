//! UI-free, end-to-end metadata enrichment service.
//!
//! One background thread owns provider configuration, credential *presence*,
//! and a bounded FIFO of items. It loads each item from a caller-supplied
//! `LibraryItem` snapshot, searches a fakeable [`MetadataSearch`] provider,
//! applies [`crate::match_model`] rules, fetches details, merges local-first,
//! persists a provider snapshot through [`EnrichmentStore`], resolves and
//! fetches artwork through [`ArtworkSink`], and reports progress as
//! [`EnrichmentEvent`]s.
//!
//! No secret, API URL, GPUI type, real credential or real network client lives
//! here: the service only sees key *presence*, fixed failure categories, and
//! provider-relative paths. A manual match wins over everything and is never
//! written back. Missing keys and disabled providers keep the item local-only.
//! Cancellation and re-enqueue invalidate older generations so late provider
//! results cannot be applied.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::artwork_bridge::{ArtworkRole, ImageUrlPolicy};
#[cfg(test)]
use crate::library::LocalMetadata;
use crate::library::{LibraryItem, MediaKind as LibraryKind};
use crate::match_model::{
    LocalItem, MatchCandidate, MatchModel, Provider as MatchProvider, ProviderId as MatchProviderId,
};
use crate::metadata::tmdb::ImageConfiguration;
use crate::metadata::{
    ExternalId, MatchConfidence, MediaKind as ProviderKind, MetadataEnrichment, MetadataMatch,
    MetadataQuery, ProviderId as MetadataProviderId, ProviderMetadata,
};
#[cfg(test)]
use crate::provider_config::KeyPresence;
use crate::provider_config::{KeyPresenceSource, Provider as ConfigProvider, ProviderConfig};
#[cfg(test)]
use std::collections::VecDeque;

/// Default bound on queued, not-yet-started items.
pub const DEFAULT_QUEUE_CAPACITY: usize = 16;
/// Confidence assigned to a provider search offer before `match_model` ranks it.
const SEARCH_CONFIDENCE: u8 = 90;

// ---------------------------------------------------------------------------
// Public boundaries (all fakeable, none carries a secret)
// ---------------------------------------------------------------------------

/// Stable identity used for coalescing, cancellation and events. A library
/// item's path is the natural key; callers with a database id can encode it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ItemKey(PathBuf);

impl ItemKey {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

impl From<PathBuf> for ItemKey {
    fn from(path: PathBuf) -> Self {
        Self(path)
    }
}

/// Fixed provider failure categories. Messages never echo a key, URL, response
/// body or transport text, so these are safe to log and display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderFailure {
    RateLimited {
        retry_after_ms: Option<u64>,
    },
    Transient,
    Auth,
    NotFound,
    Invalid,
    /// Internal: the request was cancelled or superseded before completion.
    Cancelled,
}

impl std::fmt::Display for ProviderFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::RateLimited { .. } => "provider rate limit exceeded",
            Self::Transient => "provider temporarily unavailable",
            Self::Auth => "provider rejected the key",
            Self::NotFound => "provider resource was not found",
            Self::Invalid => "provider returned invalid data",
            Self::Cancelled => "request was cancelled",
        })
    }
}

/// Search/details boundary. An implementation owns its own key internally; the
/// trait never exposes it. `image_configuration` is optional because artwork
/// can still be served from local files or the cache without it.
pub trait MetadataSearch: Send + Sync {
    fn provider(&self) -> ConfigProvider;
    fn search(&self, query: &MetadataQuery) -> Result<Vec<ProviderMetadata>, ProviderFailure>;
    fn details(&self, id: &ExternalId) -> Result<ProviderMetadata, ProviderFailure>;
    fn image_configuration(&self) -> Option<ImageConfiguration> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreError {
    Unavailable,
    Rejected,
}

/// The item's manual override, read-only from the service's point of view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualSnapshot {
    pub provider: ConfigProvider,
    pub provider_id: String,
    pub kind: ProviderKind,
    pub confidence: u8,
}

/// Local-first provider snapshot persisted by the caller's store. Field names
/// and bounds mirror `library_db::ProviderMetadata` for a direct adapter.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderSnapshot {
    pub kind: String,
    pub provider: String,
    pub provider_id: String,
    pub title: Option<String>,
    pub year: Option<i64>,
    pub overview: Option<String>,
    pub rating: Option<f64>,
    pub runtime_seconds: Option<i64>,
    pub genres: Vec<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub fetched_at: i64,
    pub revision: i64,
}

/// Persistence boundary. There is deliberately no "save manual match" method:
/// the service cannot overwrite a user's choice.
pub trait EnrichmentStore: Send + Sync {
    fn load_manual_match(&self, key: &ItemKey) -> Option<ManualSnapshot>;
    fn save_provider_metadata(
        &self,
        key: &ItemKey,
        value: &ProviderSnapshot,
    ) -> Result<(), StoreError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtworkFailure {
    Unavailable,
    Cancelled,
}

/// Resolves artwork via `artwork_bridge` and fetches/stores via `artwork_fetch`.
/// Returns the cache path once bytes are available.
pub trait ArtworkSink: Send + Sync {
    fn fetch(
        &self,
        item: &LibraryItem,
        provider: &ProviderMetadata,
        policy: Option<&ImageUrlPolicy>,
        role: ArtworkRole,
    ) -> Result<Option<PathBuf>, ArtworkFailure>;
}

/// Production artwork adapter. It performs no metadata or database work and
/// delegates URL validation to `artwork_bridge` and downloads to `artwork_fetch`.
pub struct BridgeArtworkSink {
    cache: crate::artwork::ArtworkCache,
    fetcher: crate::artwork_fetch::ArtworkFetchService,
    max_bytes: usize,
}

impl BridgeArtworkSink {
    pub fn new(cache: crate::artwork::ArtworkCache) -> Self {
        Self::with_max_bytes(cache, 4 * 1024 * 1024)
    }

    pub fn with_max_bytes(cache: crate::artwork::ArtworkCache, max_bytes: usize) -> Self {
        let fetcher = crate::artwork_fetch::ArtworkFetchService::new(cache.clone());
        Self {
            cache,
            fetcher,
            max_bytes,
        }
    }
}

impl ArtworkSink for BridgeArtworkSink {
    fn fetch(
        &self,
        item: &LibraryItem,
        provider: &ProviderMetadata,
        policy: Option<&ImageUrlPolicy>,
        role: ArtworkRole,
    ) -> Result<Option<PathBuf>, ArtworkFailure> {
        let request = crate::artwork_bridge::ArtworkRequest {
            item,
            role,
            provider: Some(provider),
            policy,
            cache: &self.cache,
        };
        match crate::artwork_bridge::resolve(&request) {
            crate::artwork_bridge::ArtworkResolution::File { path, .. } => Ok(Some(path)),
            crate::artwork_bridge::ArtworkResolution::Url { url, key, .. } => {
                let ticket = self
                    .fetcher
                    .request(crate::artwork_fetch::ArtworkFetchRequest::new(
                        url,
                        key,
                        self.max_bytes,
                    ))
                    .map_err(map_artwork_error)?;
                ticket.wait().map(Some).map_err(map_artwork_error)
            }
            crate::artwork_bridge::ArtworkResolution::Placeholder { .. } => Ok(None),
        }
    }
}

fn map_artwork_error(error: crate::artwork_fetch::ArtworkFetchError) -> ArtworkFailure {
    match error.kind {
        crate::artwork_fetch::ArtworkFetchErrorKind::Cancelled => ArtworkFailure::Cancelled,
        _ => ArtworkFailure::Unavailable,
    }
}

// ---------------------------------------------------------------------------
// Events and outcomes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressStage {
    Searching,
    Matching,
    Details,
    Metadata,
    Artwork,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnrichmentFailure {
    Provider(ProviderFailure),
    Store(StoreError),
    Artwork(ArtworkFailure),
}

#[derive(Debug, Clone, PartialEq)]
pub enum EnrichmentEvent {
    /// Enrichment finished. `metadata: None` means local-only (missing key or
    /// disabled provider); local values were never replaced either way.
    Enriched {
        key: ItemKey,
        metadata: Option<ProviderMetadata>,
        confidence: Option<MatchConfidence>,
    },
    /// No automatic match was safe; the candidates are offered for review.
    NeedsMatch {
        key: ItemKey,
        candidates: Vec<MatchCandidate>,
    },
    /// A sub-operation failed. Metadata enrichment may still have succeeded.
    Failed {
        key: ItemKey,
        reason: EnrichmentFailure,
    },
    ArtworkReady {
        key: ItemKey,
        role: ArtworkRole,
        path: PathBuf,
    },
    Progress {
        key: ItemKey,
        stage: ProgressStage,
    },
}

impl EnrichmentEvent {
    pub fn key(&self) -> &ItemKey {
        match self {
            Self::Enriched { key, .. }
            | Self::NeedsMatch { key, .. }
            | Self::Failed { key, .. }
            | Self::ArtworkReady { key, .. }
            | Self::Progress { key, .. } => key,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueResult {
    Accepted,
    Coalesced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueError {
    QueueFull,
    Shutdown,
}

/// Knobs for tests and deployments. `min_interval: None` derives the provider
/// pacing from configuration (conservative defaults to two requests/second).
#[derive(Debug, Clone, Copy)]
pub struct EnrichmentOptions {
    pub queue_capacity: usize,
    pub min_interval: Option<Duration>,
    pub max_retries: u32,
    pub backoff_cap: Duration,
}

impl Default for EnrichmentOptions {
    fn default() -> Self {
        Self {
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            min_interval: None,
            max_retries: 2,
            backoff_cap: Duration::from_secs(2),
        }
    }
}

// ---------------------------------------------------------------------------
// Coalescing / generation bookkeeping
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CoordinatorState {
    active: HashSet<ItemKey>,
    generations: HashMap<ItemKey, u64>,
    seq: u64,
}

#[derive(Default)]
struct Coordinator {
    state: Mutex<CoordinatorState>,
}

impl Coordinator {
    fn try_claim(&self, key: &ItemKey) -> Option<u64> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.active.contains(key) {
            return None;
        }
        state.seq += 1;
        let generation = state.seq;
        state.active.insert(key.clone());
        state.generations.insert(key.clone(), generation);
        Some(generation)
    }

    fn is_current(&self, key: &ItemKey, generation: u64) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generations
            .get(key)
            == Some(&generation)
    }

    fn release(&self, key: &ItemKey, generation: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.generations.get(key) == Some(&generation) {
            state.active.remove(key);
            state.generations.remove(key);
        }
    }

    /// Cancel (and re-enqueue) makes any in-flight result stale immediately,
    /// without waiting for a command to travel through the bounded queue.
    fn invalidate(&self, key: &ItemKey) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.seq += 1;
        let generation = state.seq;
        state.generations.insert(key.clone(), generation);
        state.active.remove(key);
    }
}

struct Request {
    key: ItemKey,
    item: LibraryItem,
    generation: u64,
}

enum Command {
    Enqueue(Box<Request>),
    UpdateConfig(ProviderConfig),
    UpdatePresence(Arc<dyn KeyPresenceSource>),
    Shutdown,
}

// ---------------------------------------------------------------------------
// Service
// ---------------------------------------------------------------------------

pub struct EnrichmentService {
    commands: Option<SyncSender<Command>>,
    coordinator: Arc<Coordinator>,
    events: Receiver<EnrichmentEvent>,
    worker: Option<JoinHandle<()>>,
}

impl EnrichmentService {
    pub fn new(
        config: ProviderConfig,
        presence: Arc<dyn KeyPresenceSource>,
        search: Arc<dyn MetadataSearch>,
        store: Arc<dyn EnrichmentStore>,
        artwork: Arc<dyn ArtworkSink>,
    ) -> Self {
        Self::new_with_options(
            config,
            presence,
            search,
            store,
            artwork,
            EnrichmentOptions::default(),
        )
    }

    pub fn new_with_options(
        config: ProviderConfig,
        presence: Arc<dyn KeyPresenceSource>,
        search: Arc<dyn MetadataSearch>,
        store: Arc<dyn EnrichmentStore>,
        artwork: Arc<dyn ArtworkSink>,
        options: EnrichmentOptions,
    ) -> Self {
        let provider = search.provider();
        let interval = pacing_interval(&config, provider, options.min_interval);
        let (command_tx, command_rx) = sync_channel(options.queue_capacity.max(1));
        let (event_tx, event_rx) = mpsc::channel();
        let coordinator = Arc::new(Coordinator::default());
        let context = WorkerCtx {
            config,
            presence,
            search,
            store,
            artwork,
            events: event_tx,
            coordinator: Arc::clone(&coordinator),
            limiter: RateLimiter::new(interval),
            options,
        };
        let worker = thread::Builder::new()
            .name("nova-enrichment".into())
            .spawn(move || run(context, command_rx))
            .expect("spawn enrichment worker");
        Self {
            commands: Some(command_tx),
            coordinator,
            events: event_rx,
            worker: Some(worker),
        }
    }

    /// Queue one item. A second request for an item already queued or in flight
    /// is coalesced; an overfull queue is reported instead of blocking.
    pub fn enqueue(&self, item: LibraryItem) -> Result<EnqueueResult, EnqueueError> {
        let key = ItemKey::new(item.path.clone());
        let Some(generation) = self.coordinator.try_claim(&key) else {
            return Ok(EnqueueResult::Coalesced);
        };
        let Some(sender) = self.commands.as_ref() else {
            self.coordinator.release(&key, generation);
            return Err(EnqueueError::Shutdown);
        };
        match sender.try_send(Command::Enqueue(Box::new(Request {
            key: key.clone(),
            item,
            generation,
        }))) {
            Ok(()) => Ok(EnqueueResult::Accepted),
            Err(TrySendError::Full(_)) => {
                self.coordinator.release(&key, generation);
                Err(EnqueueError::QueueFull)
            }
            Err(TrySendError::Disconnected(_)) => {
                self.coordinator.release(&key, generation);
                Err(EnqueueError::Shutdown)
            }
        }
    }

    /// Invalidate any queued or in-flight work for an item.
    pub fn cancel(&self, key: &ItemKey) {
        self.coordinator.invalidate(key);
    }

    pub fn update_config(&self, config: ProviderConfig) -> Result<(), EnqueueError> {
        let sender = self.commands.as_ref().ok_or(EnqueueError::Shutdown)?;
        sender
            .send(Command::UpdateConfig(config))
            .map_err(|_| EnqueueError::Shutdown)
    }

    pub fn update_presence(
        &self,
        presence: Arc<dyn KeyPresenceSource>,
    ) -> Result<(), EnqueueError> {
        let sender = self.commands.as_ref().ok_or(EnqueueError::Shutdown)?;
        sender
            .send(Command::UpdatePresence(presence))
            .map_err(|_| EnqueueError::Shutdown)
    }

    pub fn recv(&self) -> Result<EnrichmentEvent, mpsc::RecvError> {
        self.events.recv()
    }

    pub fn try_recv(&self) -> Result<EnrichmentEvent, mpsc::TryRecvError> {
        self.events.try_recv()
    }

    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<EnrichmentEvent, mpsc::RecvTimeoutError> {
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

impl Drop for EnrichmentService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------------------
// Worker
// ---------------------------------------------------------------------------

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

fn pacing_interval(
    config: &ProviderConfig,
    provider: ConfigProvider,
    override_interval: Option<Duration>,
) -> Duration {
    if let Some(interval) = override_interval {
        return interval;
    }
    let per_second = config
        .settings(provider)
        .rate_limit
        .max_requests_per_second()
        .max(1) as u64;
    Duration::from_millis(1000 / per_second)
}

struct WorkerCtx {
    config: ProviderConfig,
    presence: Arc<dyn KeyPresenceSource>,
    search: Arc<dyn MetadataSearch>,
    store: Arc<dyn EnrichmentStore>,
    artwork: Arc<dyn ArtworkSink>,
    events: mpsc::Sender<EnrichmentEvent>,
    coordinator: Arc<Coordinator>,
    limiter: RateLimiter,
    options: EnrichmentOptions,
}

impl WorkerCtx {
    fn emit(&self, event: EnrichmentEvent) {
        let _ = self.events.send(event);
    }
}

fn run(mut ctx: WorkerCtx, commands: Receiver<Command>) {
    loop {
        match commands.recv() {
            Ok(Command::Enqueue(request)) => process(*request, &mut ctx),
            Ok(Command::UpdateConfig(config)) => {
                let interval =
                    pacing_interval(&config, ctx.search.provider(), ctx.options.min_interval);
                ctx.config = config;
                ctx.limiter = RateLimiter::new(interval);
            }
            Ok(Command::UpdatePresence(presence)) => ctx.presence = presence,
            Ok(Command::Shutdown) | Err(_) => break,
        }
    }
}

fn call_with_retry<T, F>(
    call: &mut F,
    key: &ItemKey,
    generation: u64,
    ctx: &mut WorkerCtx,
) -> Result<T, ProviderFailure>
where
    F: FnMut() -> Result<T, ProviderFailure>,
{
    let mut retries = 0;
    loop {
        if !ctx.coordinator.is_current(key, generation) {
            return Err(ProviderFailure::Cancelled);
        }
        ctx.limiter.wait();
        match call() {
            Ok(value) => return Ok(value),
            Err(ProviderFailure::RateLimited { retry_after_ms }) => {
                if retries >= ctx.options.max_retries {
                    return Err(ProviderFailure::RateLimited { retry_after_ms });
                }
                thread::sleep(backoff(retries, retry_after_ms, ctx.options.backoff_cap));
                retries += 1;
            }
            Err(ProviderFailure::Transient) if retries < ctx.options.max_retries => {
                thread::sleep(backoff(retries, None, ctx.options.backoff_cap));
                retries += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

fn backoff(retries: u32, retry_after_ms: Option<u64>, cap: Duration) -> Duration {
    let delay = retry_after_ms
        .map(Duration::from_millis)
        .unwrap_or_else(|| Duration::from_millis(100_u64 << retries.min(8)));
    delay.min(cap)
}

fn process(request: Request, ctx: &mut WorkerCtx) {
    let key = request.key.clone();
    let generation = request.generation;
    let current = |ctx: &WorkerCtx| ctx.coordinator.is_current(&key, generation);

    // Missing key or disabled provider: nothing leaves this process.
    if ctx.config.is_local_only(ctx.presence.as_ref())
        || !ctx
            .config
            .enrichment_enabled(ctx.search.provider(), ctx.presence.as_ref())
    {
        ctx.emit(EnrichmentEvent::Enriched {
            key: key.clone(),
            metadata: None,
            confidence: None,
        });
        ctx.emit(EnrichmentEvent::Progress {
            key: key.clone(),
            stage: ProgressStage::Done,
        });
        ctx.coordinator.release(&key, generation);
        return;
    }

    ctx.emit(EnrichmentEvent::Progress {
        key: key.clone(),
        stage: ProgressStage::Searching,
    });

    let provider = ctx.search.provider();
    let match_provider = to_match_provider(provider);
    let metadata_provider = to_metadata_provider(provider);
    let provider_kind = to_provider_kind(request.item.kind);

    let (target, target_confidence) = match ctx.store.load_manual_match(&key) {
        Some(manual) => {
            let id = manual.provider_id.clone();
            (
                ExternalId::new(metadata_provider, manual.kind, id),
                Some(MatchConfidence::ExactId),
            )
        }
        None => {
            let search = Arc::clone(&ctx.search);
            let query = query_for(&request.item, provider, match_provider, provider_kind);
            let results =
                match call_with_retry(&mut || search.search(&query), &key, generation, ctx) {
                    Ok(results) => results,
                    Err(error) => {
                        if current(ctx) && error != ProviderFailure::Cancelled {
                            ctx.emit(EnrichmentEvent::Failed {
                                key: key.clone(),
                                reason: EnrichmentFailure::Provider(error),
                            });
                        }
                        ctx.coordinator.release(&key, generation);
                        return;
                    }
                };
            if !current(ctx) {
                ctx.coordinator.release(&key, generation);
                return;
            }

            ctx.emit(EnrichmentEvent::Progress {
                key: key.clone(),
                stage: ProgressStage::Matching,
            });
            let mut model = MatchModel::new(LocalItem::from_library(&request.item));
            let candidates: Vec<MatchCandidate> = results
                .iter()
                .filter_map(|candidate| candidate_from(candidate, match_provider))
                .collect();
            model.refresh(candidates);
            match model.active() {
                Some(active) => {
                    let id = active.key.id.clone();
                    (
                        ExternalId::new(metadata_provider, provider_kind, id.clone()),
                        Some(confidence_for(&request.item, match_provider, &id)),
                    )
                }
                None => {
                    ctx.emit(EnrichmentEvent::NeedsMatch {
                        key: key.clone(),
                        candidates: model.candidates().to_vec(),
                    });
                    ctx.emit(EnrichmentEvent::Progress {
                        key: key.clone(),
                        stage: ProgressStage::Done,
                    });
                    ctx.coordinator.release(&key, generation);
                    return;
                }
            }
        }
    };
    if !current(ctx) {
        ctx.coordinator.release(&key, generation);
        return;
    }

    ctx.emit(EnrichmentEvent::Progress {
        key: key.clone(),
        stage: ProgressStage::Details,
    });
    let search = Arc::clone(&ctx.search);
    let details = match call_with_retry(&mut || search.details(&target), &key, generation, ctx) {
        Ok(details) => details,
        Err(error) => {
            if current(ctx) && error != ProviderFailure::Cancelled {
                ctx.emit(EnrichmentEvent::Failed {
                    key: key.clone(),
                    reason: EnrichmentFailure::Provider(error),
                });
            }
            ctx.coordinator.release(&key, generation);
            return;
        }
    };
    if !current(ctx) {
        ctx.coordinator.release(&key, generation);
        return;
    }

    let enrichment = MetadataEnrichment::from_match(
        request.item.metadata.clone(),
        MetadataMatch::Matched {
            metadata: details.clone(),
            confidence: MatchConfidence::TitleYear,
        },
    )
    .expect("a matched result always builds enrichment");
    let snapshot = build_snapshot(&request.item, &enrichment, &target, provider);

    ctx.emit(EnrichmentEvent::Progress {
        key: key.clone(),
        stage: ProgressStage::Metadata,
    });
    if let Err(error) = ctx.store.save_provider_metadata(&key, &snapshot) {
        if current(ctx) {
            ctx.emit(EnrichmentEvent::Failed {
                key: key.clone(),
                reason: EnrichmentFailure::Store(error),
            });
        }
        ctx.coordinator.release(&key, generation);
        return;
    }
    if !current(ctx) {
        ctx.coordinator.release(&key, generation);
        return;
    }

    ctx.emit(EnrichmentEvent::Enriched {
        key: key.clone(),
        metadata: Some(details.clone()),
        confidence: target_confidence,
    });

    ctx.emit(EnrichmentEvent::Progress {
        key: key.clone(),
        stage: ProgressStage::Artwork,
    });
    let policy = ctx
        .search
        .image_configuration()
        .and_then(|configuration| ImageUrlPolicy::from_tmdb(&configuration).ok());
    for role in ArtworkRole::ALL {
        if !current(ctx) {
            ctx.coordinator.release(&key, generation);
            return;
        }
        match ctx
            .artwork
            .fetch(&request.item, &details, policy.as_ref(), role)
        {
            Ok(Some(path)) => ctx.emit(EnrichmentEvent::ArtworkReady {
                key: key.clone(),
                role,
                path,
            }),
            Ok(None) => {}
            Err(error) => ctx.emit(EnrichmentEvent::Failed {
                key: key.clone(),
                reason: EnrichmentFailure::Artwork(error),
            }),
        }
    }
    ctx.emit(EnrichmentEvent::Progress {
        key: key.clone(),
        stage: ProgressStage::Done,
    });
    ctx.coordinator.release(&key, generation);
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

fn to_match_provider(provider: ConfigProvider) -> MatchProvider {
    match provider {
        ConfigProvider::Tmdb => MatchProvider::Tmdb,
        ConfigProvider::Tvdb => MatchProvider::Tvdb,
    }
}

fn to_metadata_provider(provider: ConfigProvider) -> MetadataProviderId {
    match provider {
        ConfigProvider::Tmdb => MetadataProviderId::Tmdb,
        ConfigProvider::Tvdb => MetadataProviderId::Tvdb,
    }
}

fn to_provider_kind(kind: LibraryKind) -> ProviderKind {
    match kind {
        LibraryKind::Episode => ProviderKind::Tv,
        LibraryKind::Movie | LibraryKind::Other => ProviderKind::Movie,
    }
}

fn provider_str(provider: ConfigProvider) -> &'static str {
    match provider {
        ConfigProvider::Tmdb => "tmdb",
        ConfigProvider::Tvdb => "tvdb",
    }
}

fn kind_str(kind: LibraryKind) -> &'static str {
    match kind {
        LibraryKind::Movie => "movie",
        LibraryKind::Episode => "episode",
        LibraryKind::Other => "other",
    }
}

fn query_for(
    item: &LibraryItem,
    provider: ConfigProvider,
    match_provider: MatchProvider,
    kind: ProviderKind,
) -> MetadataQuery {
    MetadataQuery {
        kind,
        title: item.metadata.title.clone(),
        year: item.metadata.year.and_then(|year| i32::try_from(year).ok()),
        external_ids: item
            .metadata
            .provider_ids
            .iter()
            .filter(|(name, _)| MatchProvider::parse(name) == Some(match_provider))
            .map(|(_, id)| ExternalId::new(to_metadata_provider(provider), kind, id.trim()))
            .collect(),
    }
}

fn candidate_from(value: &ProviderMetadata, provider: MatchProvider) -> Option<MatchCandidate> {
    let key = MatchProviderId::new(provider, value.external_id.value.trim()).ok()?;
    let kind = match value.external_id.kind {
        ProviderKind::Tv => LibraryKind::Episode,
        ProviderKind::Movie => LibraryKind::Movie,
    };
    MatchCandidate::new(
        key,
        value.title.clone().unwrap_or_default(),
        value.year.and_then(|year| u32::try_from(year).ok()),
        kind,
        SEARCH_CONFIDENCE,
    )
    .ok()
}

fn confidence_for(item: &LibraryItem, provider: MatchProvider, id: &str) -> MatchConfidence {
    if item
        .metadata
        .provider_ids
        .iter()
        .any(|(name, value)| MatchProvider::parse(name) == Some(provider) && value.trim() == id)
    {
        MatchConfidence::ExactId
    } else {
        MatchConfidence::TitleYear
    }
}

fn build_snapshot(
    item: &LibraryItem,
    enrichment: &MetadataEnrichment,
    target: &ExternalId,
    provider: ConfigProvider,
) -> ProviderSnapshot {
    let fetched_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    ProviderSnapshot {
        kind: kind_str(item.kind).to_owned(),
        provider: provider_str(provider).to_owned(),
        provider_id: target.value.clone(),
        title: enrichment.title().map(ToOwned::to_owned),
        year: enrichment.year().map(i64::from),
        overview: enrichment.overview().map(ToOwned::to_owned),
        rating: None,
        runtime_seconds: item
            .metadata
            .runtime_secs
            .and_then(|seconds| i64::try_from(seconds).ok()),
        genres: enrichment.genres().to_vec(),
        poster_path: enrichment.poster_path().map(ToOwned::to_owned),
        backdrop_path: enrichment.backdrop_path().map(ToOwned::to_owned),
        fetched_at,
        revision: 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::SidecarContext;
    use std::sync::Condvar;

    const VALID_KEY_PRESENCE: KeyPresence = KeyPresence::Configured;

    fn options() -> EnrichmentOptions {
        EnrichmentOptions {
            queue_capacity: 8,
            min_interval: Some(Duration::ZERO),
            max_retries: 2,
            backoff_cap: Duration::from_millis(2),
        }
    }

    fn enabled_config() -> ProviderConfig {
        let mut config = ProviderConfig::default();
        config.tmdb.enabled = true;
        config
    }

    #[derive(Clone, Copy)]
    struct Presence {
        tmdb: KeyPresence,
    }

    impl KeyPresenceSource for Presence {
        fn presence(&self, target: &str) -> KeyPresence {
            if target == ConfigProvider::Tmdb.credential_target_name() {
                self.tmdb
            } else {
                KeyPresence::Missing
            }
        }
    }

    fn item(path: &str, title: &str, year: Option<u32>, ids: &[(&str, &str)]) -> LibraryItem {
        LibraryItem {
            path: PathBuf::from(path),
            kind: LibraryKind::Movie,
            metadata: LocalMetadata {
                title: Some(title.to_owned()),
                year,
                provider_ids: ids
                    .iter()
                    .map(|(provider, id)| ((*provider).to_owned(), (*id).to_owned()))
                    .collect(),
                ..LocalMetadata::default()
            },
            metadata_issue: None,
            sidecars: SidecarContext::default(),
        }
    }

    fn provider_metadata(id: &str, title: &str, year: i32) -> ProviderMetadata {
        ProviderMetadata {
            external_id: ExternalId::new(MetadataProviderId::Tmdb, ProviderKind::Movie, id),
            title: Some(title.to_owned()),
            original_title: Some(title.to_owned()),
            year: Some(year),
            overview: Some("provider overview".into()),
            genres: vec!["Action".into()],
            poster_path: Some("/poster.jpg".into()),
            backdrop_path: Some("/backdrop.jpg".into()),
        }
    }

    fn find<F: FnMut(&EnrichmentEvent) -> bool>(
        events: &[EnrichmentEvent],
        mut predicate: F,
    ) -> Option<&EnrichmentEvent> {
        events.iter().find(|event| predicate(event))
    }

    fn start(
        config: ProviderConfig,
        presence: Presence,
        search: Arc<dyn MetadataSearch>,
        store: Arc<dyn EnrichmentStore>,
        artwork: Arc<dyn ArtworkSink>,
        opts: EnrichmentOptions,
    ) -> EnrichmentService {
        EnrichmentService::new_with_options(
            config,
            Arc::new(presence),
            search,
            store,
            artwork,
            opts,
        )
    }

    #[derive(Default)]
    struct GateState {
        entered: bool,
        released: bool,
    }

    #[derive(Default)]
    struct Gate {
        state: Mutex<GateState>,
        cond: Condvar,
    }

    impl Gate {
        fn wait(&self) {
            let mut state = self.state.lock().unwrap();
            state.entered = true;
            self.cond.notify_all();
            while !state.released {
                state = self.cond.wait(state).unwrap();
            }
        }

        fn await_entered(&self) {
            let mut state = self.state.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while !state.entered {
                let (next, outcome) = self
                    .cond
                    .wait_timeout(state, deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
                state = next;
                if outcome.timed_out() {
                    break;
                }
            }
            assert!(state.entered, "provider was never entered");
        }

        fn unblock(&self) {
            let mut state = self.state.lock().unwrap();
            state.released = true;
            self.cond.notify_all();
        }
    }

    struct FakeProvider {
        provider: ConfigProvider,
        results: Mutex<Vec<ProviderMetadata>>,
        details: Mutex<HashMap<String, ProviderMetadata>>,
        failures: Mutex<VecDeque<ProviderFailure>>,
        gate: Option<Arc<Gate>>,
        calls: AtomicUsize,
        search_calls: AtomicUsize,
    }

    impl FakeProvider {
        fn new() -> Self {
            Self {
                provider: ConfigProvider::Tmdb,
                results: Mutex::new(Vec::new()),
                details: Mutex::new(HashMap::new()),
                failures: Mutex::new(VecDeque::new()),
                gate: None,
                calls: AtomicUsize::new(0),
                search_calls: AtomicUsize::new(0),
            }
        }

        fn with(mut self, configure: impl FnOnce(&mut Self)) -> Self {
            configure(&mut self);
            self
        }

        fn with_gate(mut self, gate: Arc<Gate>) -> Self {
            self.gate = Some(gate);
            self
        }

        fn next_failure(&self) -> Option<ProviderFailure> {
            self.failures.lock().unwrap().pop_front()
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn search_calls(&self) -> usize {
            self.search_calls.load(Ordering::SeqCst)
        }
    }

    impl MetadataSearch for FakeProvider {
        fn provider(&self) -> ConfigProvider {
            self.provider
        }

        fn search(&self, _query: &MetadataQuery) -> Result<Vec<ProviderMetadata>, ProviderFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.search_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.wait();
            }
            if let Some(failure) = self.next_failure() {
                return Err(failure);
            }
            Ok(self.results.lock().unwrap().clone())
        }

        fn details(&self, id: &ExternalId) -> Result<ProviderMetadata, ProviderFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(failure) = self.next_failure() {
                return Err(failure);
            }
            self.details
                .lock()
                .unwrap()
                .get(&id.value)
                .cloned()
                .ok_or(ProviderFailure::NotFound)
        }
    }

    struct FakeStore {
        manual: Mutex<Option<ManualSnapshot>>,
        saved: Mutex<Vec<(ItemKey, ProviderSnapshot)>>,
        fail_save: AtomicBool,
    }

    impl FakeStore {
        fn new() -> Self {
            Self {
                manual: Mutex::new(None),
                saved: Mutex::new(Vec::new()),
                fail_save: AtomicBool::new(false),
            }
        }

        fn with_manual(self, manual: ManualSnapshot) -> Self {
            *self.manual.lock().unwrap() = Some(manual);
            self
        }

        fn fail_save(self) -> Self {
            self.fail_save.store(true, Ordering::SeqCst);
            self
        }

        fn saved(&self) -> Vec<(ItemKey, ProviderSnapshot)> {
            self.saved.lock().unwrap().clone()
        }
    }

    impl EnrichmentStore for FakeStore {
        fn load_manual_match(&self, _key: &ItemKey) -> Option<ManualSnapshot> {
            self.manual.lock().unwrap().clone()
        }

        fn save_provider_metadata(
            &self,
            key: &ItemKey,
            value: &ProviderSnapshot,
        ) -> Result<(), StoreError> {
            if self.fail_save.load(Ordering::SeqCst) {
                return Err(StoreError::Rejected);
            }
            self.saved
                .lock()
                .unwrap()
                .push((key.clone(), value.clone()));
            Ok(())
        }
    }

    struct FakeArtwork {
        paths: Mutex<HashMap<ArtworkRole, PathBuf>>,
        failures: Mutex<HashSet<ArtworkRole>>,
        calls: AtomicUsize,
    }

    impl FakeArtwork {
        fn new() -> Self {
            Self {
                paths: Mutex::new(HashMap::new()),
                failures: Mutex::new(HashSet::new()),
                calls: AtomicUsize::new(0),
            }
        }

        fn with_poster(self, path: &str) -> Self {
            self.paths
                .lock()
                .unwrap()
                .insert(ArtworkRole::Poster, PathBuf::from(path));
            self
        }

        fn fail_poster(self) -> Self {
            self.failures.lock().unwrap().insert(ArtworkRole::Poster);
            self
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl ArtworkSink for FakeArtwork {
        fn fetch(
            &self,
            _item: &LibraryItem,
            _provider: &ProviderMetadata,
            _policy: Option<&ImageUrlPolicy>,
            role: ArtworkRole,
        ) -> Result<Option<PathBuf>, ArtworkFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.failures.lock().unwrap().contains(&role) {
                return Err(ArtworkFailure::Unavailable);
            }
            Ok(self.paths.lock().unwrap().get(&role).cloned())
        }
    }

    fn collect_until_terminal(service: &EnrichmentService, key: &ItemKey) -> Vec<EnrichmentEvent> {
        let mut events = Vec::new();
        loop {
            let event = service
                .recv_timeout(Duration::from_secs(3))
                .expect("no terminal event before timeout");
            let terminal = matches!(
                &event,
                EnrichmentEvent::Enriched { key: k, .. }
                    | EnrichmentEvent::Failed { key: k, .. }
                    | EnrichmentEvent::NeedsMatch { key: k, .. }
                    if k == key
            );
            events.push(event);
            if terminal {
                return events;
            }
        }
    }

    fn drain(service: &EnrichmentService, timeout: Duration) -> Vec<EnrichmentEvent> {
        let mut events = Vec::new();
        while let Ok(event) = service.recv_timeout(timeout) {
            events.push(event);
        }
        events
    }

    #[test]
    fn success_merges_local_first_persists_and_reports_artwork() {
        let item = item(
            "C:/media/matrix.mkv",
            "Matrix local title",
            Some(1999),
            &[("tmdb", "603")],
        );
        let key = ItemKey::new(&item.path);
        let provider = Arc::new(FakeProvider::new().with(|provider| {
            provider
                .results
                .lock()
                .unwrap()
                .push(provider_metadata("603", "The Matrix", 1999));
            provider
                .details
                .lock()
                .unwrap()
                .insert("603".into(), provider_metadata("603", "The Matrix", 1999));
        }));
        let store = Arc::new(FakeStore::new());
        let artwork = Arc::new(FakeArtwork::new().with_poster("C:/cache/poster.png"));
        let mut service = start(
            enabled_config(),
            Presence {
                tmdb: VALID_KEY_PRESENCE,
            },
            provider.clone(),
            store.clone(),
            artwork.clone(),
            options(),
        );

        assert_eq!(service.enqueue(item), Ok(EnqueueResult::Accepted));
        let events = collect_until_terminal(&service, &key);
        let enriched = find(&events, |event| {
            matches!(event, EnrichmentEvent::Enriched { .. })
        })
        .expect("enriched event");
        match enriched {
            EnrichmentEvent::Enriched {
                metadata: Some(metadata),
                confidence: Some(MatchConfidence::ExactId),
                ..
            } => assert_eq!(metadata.external_id.value, "603"),
            other => panic!("unexpected event: {other:?}"),
        }
        let saved = &store.saved()[0].1;
        assert_eq!(saved.title.as_deref(), Some("Matrix local title"));
        assert_eq!(saved.overview.as_deref(), Some("provider overview"));
        assert_eq!(saved.provider_id, "603");

        let ready = drain(&service, Duration::from_millis(300));
        let paths: Vec<_> = ready
            .iter()
            .filter_map(|event| match event {
                EnrichmentEvent::ArtworkReady { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(paths, vec![PathBuf::from("C:/cache/poster.png")]);
        assert_eq!(artwork.calls(), 3);
        service.shutdown();
        assert_eq!(provider.calls(), 2);
    }

    #[test]
    fn ambiguous_search_emits_needs_match_without_persisting() {
        let item = item("C:/media/array.mkv", "The Array", None, &[]);
        let key = ItemKey::new(&item.path);
        let provider = Arc::new(FakeProvider::new().with(|provider| {
            let mut results = provider.results.lock().unwrap();
            results.push(provider_metadata("1", "The Array", 2021));
            results.push(provider_metadata("2", "The Array", 2021));
        }));
        let store = Arc::new(FakeStore::new());
        let service = start(
            enabled_config(),
            Presence {
                tmdb: VALID_KEY_PRESENCE,
            },
            provider,
            store.clone(),
            Arc::new(FakeArtwork::new()),
            options(),
        );

        service.enqueue(item).unwrap();
        let events = collect_until_terminal(&service, &key);
        let needs_match = find(&events, |event| {
            matches!(event, EnrichmentEvent::NeedsMatch { .. })
        })
        .expect("needs-match event");
        match needs_match {
            EnrichmentEvent::NeedsMatch { candidates, .. } => assert_eq!(candidates.len(), 2),
            _ => unreachable!(),
        }
        assert!(store.saved().is_empty());
    }

    #[test]
    fn manual_match_takes_precedence_and_is_never_overwritten() {
        let item = item("C:/media/show.mkv", "Local", Some(1999), &[]);
        let key = ItemKey::new(&item.path);
        let provider = Arc::new(FakeProvider::new().with(|provider| {
            provider
                .details
                .lock()
                .unwrap()
                .insert("42".into(), provider_metadata("42", "Manual pick", 2001));
        }));
        let store = Arc::new(FakeStore::new().with_manual(ManualSnapshot {
            provider: ConfigProvider::Tmdb,
            provider_id: "42".into(),
            kind: ProviderKind::Movie,
            confidence: 100,
        }));
        let service = start(
            enabled_config(),
            Presence {
                tmdb: VALID_KEY_PRESENCE,
            },
            provider.clone(),
            store.clone(),
            Arc::new(FakeArtwork::new()),
            options(),
        );

        service.enqueue(item).unwrap();
        let events = collect_until_terminal(&service, &key);
        assert!(find(&events, |event| {
            matches!(event, EnrichmentEvent::Enriched { .. })
        })
        .is_some());
        assert_eq!(store.saved()[0].1.provider_id, "42");
        assert_eq!(
            provider.search_calls(),
            0,
            "manual match skips automatic search"
        );
        // No manual-save method exists on the persistence trait.
        assert_eq!(store.saved().len(), 1);
    }

    #[test]
    fn missing_key_keeps_result_local_only() {
        let item = item("C:/media/local.mkv", "Local", Some(2020), &[]);
        let key = ItemKey::new(&item.path);
        let provider = Arc::new(FakeProvider::new());
        let store = Arc::new(FakeStore::new());
        let service = start(
            enabled_config(),
            Presence {
                tmdb: KeyPresence::Missing,
            },
            provider.clone(),
            store.clone(),
            Arc::new(FakeArtwork::new()),
            options(),
        );

        service.enqueue(item).unwrap();
        let events = collect_until_terminal(&service, &key);
        match find(&events, |event| {
            matches!(event, EnrichmentEvent::Enriched { .. })
        })
        .unwrap()
        {
            EnrichmentEvent::Enriched {
                metadata: None,
                confidence: None,
                ..
            } => {}
            other => panic!("expected local-only result, got {other:?}"),
        }
        assert_eq!(provider.calls(), 0);
        assert!(store.saved().is_empty());
    }

    #[test]
    fn disabled_provider_keeps_result_local_only() {
        let item = item("C:/media/off.mkv", "Local", None, &[]);
        let key = ItemKey::new(&item.path);
        let provider = Arc::new(FakeProvider::new());
        let service = start(
            ProviderConfig::default(), // enabled = false
            Presence {
                tmdb: VALID_KEY_PRESENCE,
            },
            provider.clone(),
            Arc::new(FakeStore::new()),
            Arc::new(FakeArtwork::new()),
            options(),
        );

        service.enqueue(item).unwrap();
        let events = collect_until_terminal(&service, &key);
        assert!(find(&events, |event| {
            matches!(event, EnrichmentEvent::Enriched { metadata: None, .. })
        })
        .is_some());
        assert_eq!(provider.calls(), 0);
    }

    #[test]
    fn rate_limited_search_is_retried_then_enriched() {
        let item = item(
            "C:/media/retry.mkv",
            "Matrix",
            Some(1999),
            &[("tmdb", "603")],
        );
        let key = ItemKey::new(&item.path);
        let provider = Arc::new(FakeProvider::new().with(|provider| {
            provider
                .failures
                .lock()
                .unwrap()
                .push_back(ProviderFailure::RateLimited {
                    retry_after_ms: Some(1),
                });
            provider
                .results
                .lock()
                .unwrap()
                .push(provider_metadata("603", "The Matrix", 1999));
            provider
                .details
                .lock()
                .unwrap()
                .insert("603".into(), provider_metadata("603", "The Matrix", 1999));
        }));
        let service = start(
            enabled_config(),
            Presence {
                tmdb: VALID_KEY_PRESENCE,
            },
            provider.clone(),
            Arc::new(FakeStore::new()),
            Arc::new(FakeArtwork::new()),
            options(),
        );

        service.enqueue(item).unwrap();
        let events = collect_until_terminal(&service, &key);
        assert!(find(&events, |event| {
            matches!(event, EnrichmentEvent::Enriched { .. })
        })
        .is_some());
        assert_eq!(provider.search_calls(), 2, "429 must be retried once");
    }

    #[test]
    fn cancel_drops_inflight_result() {
        let gate = Arc::new(Gate::default());
        let item = item(
            "C:/media/cancel.mkv",
            "Matrix",
            Some(1999),
            &[("tmdb", "603")],
        );
        let key = ItemKey::new(&item.path);
        let provider = Arc::new(
            FakeProvider::new()
                .with_gate(gate.clone())
                .with(|provider| {
                    provider.results.lock().unwrap().push(provider_metadata(
                        "603",
                        "The Matrix",
                        1999,
                    ));
                    provider
                        .details
                        .lock()
                        .unwrap()
                        .insert("603".into(), provider_metadata("603", "The Matrix", 1999));
                }),
        );
        let store = Arc::new(FakeStore::new());
        let service = start(
            enabled_config(),
            Presence {
                tmdb: VALID_KEY_PRESENCE,
            },
            provider.clone(),
            store.clone(),
            Arc::new(FakeArtwork::new()),
            options(),
        );

        service.enqueue(item).unwrap();
        gate.await_entered();
        service.cancel(&key);
        gate.unblock();
        let events = drain(&service, Duration::from_millis(200));
        assert!(find(&events, |event| {
            matches!(
                event,
                EnrichmentEvent::Enriched { .. }
                    | EnrichmentEvent::Failed { .. }
                    | EnrichmentEvent::NeedsMatch { .. }
            )
        })
        .is_none());
        assert!(store.saved().is_empty());
        assert_eq!(provider.search_calls(), 1);
    }

    #[test]
    fn stale_inflight_result_is_dropped_after_cancel_and_reenqueue() {
        let gate = Arc::new(Gate::default());
        let item = item(
            "C:/media/stale.mkv",
            "Matrix",
            Some(1999),
            &[("tmdb", "603")],
        );
        let key = ItemKey::new(&item.path);
        let provider = Arc::new(
            FakeProvider::new()
                .with_gate(gate.clone())
                .with(|provider| {
                    provider.results.lock().unwrap().push(provider_metadata(
                        "603",
                        "The Matrix",
                        1999,
                    ));
                    provider
                        .details
                        .lock()
                        .unwrap()
                        .insert("603".into(), provider_metadata("603", "The Matrix", 1999));
                }),
        );
        let service = start(
            enabled_config(),
            Presence {
                tmdb: VALID_KEY_PRESENCE,
            },
            provider.clone(),
            Arc::new(FakeStore::new()),
            Arc::new(FakeArtwork::new()),
            options(),
        );

        service.enqueue(item.clone()).unwrap();
        gate.await_entered();
        service.cancel(&key);
        assert_eq!(service.enqueue(item), Ok(EnqueueResult::Accepted));
        gate.unblock();
        let events = collect_until_terminal(&service, &key);
        let enriched: Vec<_> = events
            .iter()
            .filter(|event| matches!(event, EnrichmentEvent::Enriched { .. }))
            .collect();
        assert_eq!(enriched.len(), 1, "only the fresh generation may complete");
        assert_eq!(provider.search_calls(), 2);
    }

    #[test]
    fn store_failure_is_reported_without_emitting_enriched() {
        let item = item(
            "C:/media/store.mkv",
            "Matrix",
            Some(1999),
            &[("tmdb", "603")],
        );
        let key = ItemKey::new(&item.path);
        let provider = Arc::new(FakeProvider::new().with(|provider| {
            provider
                .results
                .lock()
                .unwrap()
                .push(provider_metadata("603", "The Matrix", 1999));
            provider
                .details
                .lock()
                .unwrap()
                .insert("603".into(), provider_metadata("603", "The Matrix", 1999));
        }));
        let service = start(
            enabled_config(),
            Presence {
                tmdb: VALID_KEY_PRESENCE,
            },
            provider,
            Arc::new(FakeStore::new().fail_save()),
            Arc::new(FakeArtwork::new()),
            options(),
        );

        service.enqueue(item).unwrap();
        let events = collect_until_terminal(&service, &key);
        assert!(find(&events, |event| {
            matches!(
                event,
                EnrichmentEvent::Failed {
                    reason: EnrichmentFailure::Store(StoreError::Rejected),
                    ..
                }
            )
        })
        .is_some());
        assert!(find(&events, |event| {
            matches!(event, EnrichmentEvent::Enriched { .. })
        })
        .is_none());
    }

    #[test]
    fn artwork_failure_is_reported_without_losing_enrichment() {
        let item = item("C:/media/art.mkv", "Matrix", Some(1999), &[("tmdb", "603")]);
        let key = ItemKey::new(&item.path);
        let provider = Arc::new(FakeProvider::new().with(|provider| {
            provider
                .results
                .lock()
                .unwrap()
                .push(provider_metadata("603", "The Matrix", 1999));
            provider
                .details
                .lock()
                .unwrap()
                .insert("603".into(), provider_metadata("603", "The Matrix", 1999));
        }));
        let service = start(
            enabled_config(),
            Presence {
                tmdb: VALID_KEY_PRESENCE,
            },
            provider,
            Arc::new(FakeStore::new()),
            Arc::new(FakeArtwork::new().fail_poster()),
            options(),
        );

        service.enqueue(item).unwrap();
        let mut events = collect_until_terminal(&service, &key);
        events.extend(drain(&service, Duration::from_millis(200)));
        assert!(find(&events, |event| {
            matches!(event, EnrichmentEvent::Enriched { .. })
        })
        .is_some());
        assert!(find(&events, |event| {
            matches!(
                event,
                EnrichmentEvent::Failed {
                    reason: EnrichmentFailure::Artwork(ArtworkFailure::Unavailable),
                    ..
                }
            )
        })
        .is_some());
        assert!(find(&events, |event| {
            matches!(event, EnrichmentEvent::ArtworkReady { .. })
        })
        .is_none());
    }

    #[test]
    fn bounded_queue_rejects_overflow_and_coalesces_duplicates() {
        let gate = Arc::new(Gate::default());
        let provider = Arc::new(FakeProvider::new().with_gate(gate.clone()));
        let service = start(
            enabled_config(),
            Presence {
                tmdb: VALID_KEY_PRESENCE,
            },
            provider,
            Arc::new(FakeStore::new()),
            Arc::new(FakeArtwork::new()),
            EnrichmentOptions {
                queue_capacity: 2,
                ..options()
            },
        );

        let first = item("C:/media/0.mkv", "One", None, &[]);
        assert_eq!(service.enqueue(first.clone()), Ok(EnqueueResult::Accepted));
        gate.await_entered();
        assert_eq!(
            service.enqueue(first),
            Ok(EnqueueResult::Coalesced),
            "in-flight item is coalesced"
        );
        assert_eq!(
            service.enqueue(item("C:/media/1.mkv", "Two", None, &[])),
            Ok(EnqueueResult::Accepted)
        );
        assert_eq!(
            service.enqueue(item("C:/media/2.mkv", "Three", None, &[])),
            Ok(EnqueueResult::Accepted)
        );
        assert_eq!(
            service.enqueue(item("C:/media/3.mkv", "Four", None, &[])),
            Err(EnqueueError::QueueFull)
        );
        gate.unblock();
        let _ = drain(&service, Duration::from_millis(300));
    }

    #[test]
    fn secret_looking_search_title_is_never_emitted() {
        let secret = "api_key=SUPER_SECRET_VALUE";
        let item = item("C:/media/safe.mkv", "Safe", None, &[]);
        let key = ItemKey::new(&item.path);
        let provider = Arc::new(FakeProvider::new().with(|provider| {
            provider
                .results
                .lock()
                .unwrap()
                .push(provider_metadata("603", secret, 1999));
        }));
        let service = start(
            enabled_config(),
            Presence {
                tmdb: VALID_KEY_PRESENCE,
            },
            provider,
            Arc::new(FakeStore::new()),
            Arc::new(FakeArtwork::new()),
            options(),
        );

        service.enqueue(item).unwrap();
        let events = collect_until_terminal(&service, &key);
        let rendered = format!("{events:?}");
        assert!(!rendered.contains(secret));
        assert!(find(&events, |event| {
            matches!(event, EnrichmentEvent::NeedsMatch { .. })
        })
        .is_some());
    }

    #[test]
    fn shutdown_joins_cleanly_and_is_idempotent() {
        let mut service = start(
            ProviderConfig::default(),
            Presence {
                tmdb: KeyPresence::Missing,
            },
            Arc::new(FakeProvider::new()),
            Arc::new(FakeStore::new()),
            Arc::new(FakeArtwork::new()),
            options(),
        );
        service.shutdown();
        service.shutdown();
        assert_eq!(
            service.enqueue(item("C:/media/x.mkv", "X", None, &[])),
            Err(EnqueueError::Shutdown)
        );
    }
}

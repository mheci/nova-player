//! UI-free visible-window artwork prefetch queue.
//!
//! The host feeds item keys and roles with a priority (current selection,
//! viewport batch, background), calls [`ArtworkPrefetcher::pump`] with an
//! injected clock, and drains [`ArtworkPrefetcher::drain_events`]. Fetching is
//! delegated to an [`ArtworkFetcher`] adapter, so this module neither knows
//! about GPUI nor performs HTTP itself. A view change calls
//! [`ArtworkPrefetcher::clear`], which bumps the generation, drops pending work
//! and cancels in-flight fetches; late completions are rejected by generation.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::artwork_bridge::ArtworkRole;
use crate::artwork_fetch::ArtworkFetchErrorKind;

/// Default bound on queued requests.
pub const DEFAULT_CAPACITY: usize = 64;
/// Default upper bound on simultaneous fetches.
pub const DEFAULT_MAX_CONCURRENCY: usize = 2;
/// One dispatch every 250 ms: four requests per second.
pub const DEFAULT_MIN_INTERVAL: Duration = Duration::from_millis(250);

const MAX_CONCURRENCY: usize = 2;
const EVENT_CAPACITY: usize = 256;

/// One item/role pair to prefetch. Item keys are the host's stable row keys.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PrefetchKey {
    pub item_key: String,
    pub role: ArtworkRole,
}

impl PrefetchKey {
    pub fn new(item_key: impl Into<String>, role: ArtworkRole) -> Self {
        Self {
            item_key: item_key.into(),
            role,
        }
    }
}

/// Higher variants run first; derived `Ord` gives selection precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PrefetchPriority {
    Background,
    Viewport,
    Selection,
}

/// Queue limits. Concurrency is clamped to 1..=2; `min_interval` is the
/// injected-clock gap between fetch starts.
#[derive(Debug, Clone, Copy)]
pub struct PrefetchOptions {
    pub capacity: usize,
    pub max_concurrency: usize,
    pub min_interval: Duration,
}

impl Default for PrefetchOptions {
    fn default() -> Self {
        Self {
            capacity: DEFAULT_CAPACITY,
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            min_interval: DEFAULT_MIN_INTERVAL,
        }
    }
}

/// Host adapter over the artwork fetch/cache layer. `cached` is the
/// cache-hit short-circuit; `fetch` returns a cache path and must honor
/// `cancel` so a view change can release it promptly.
pub trait ArtworkFetcher: Send + Sync + 'static {
    fn cached(&self, key: &PrefetchKey) -> Option<PathBuf>;
    fn fetch(
        &self,
        key: &PrefetchKey,
        cancel: &AtomicBool,
    ) -> Result<PathBuf, ArtworkFetchErrorKind>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefetchProgress {
    pub generation: u64,
    pub queued: usize,
    pub running: usize,
    pub completed: usize,
    pub failed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtworkPrefetchEvent {
    Requested {
        generation: u64,
        key: PrefetchKey,
        priority: PrefetchPriority,
    },
    Ready {
        generation: u64,
        key: PrefetchKey,
        path: PathBuf,
    },
    Failed {
        generation: u64,
        key: PrefetchKey,
        class: ArtworkFetchErrorKind,
    },
    Progress(PrefetchProgress),
}

struct QueuedJob {
    key: PrefetchKey,
    priority: PrefetchPriority,
    seq: u64,
}

impl PartialEq for QueuedJob {
    fn eq(&self, other: &Self) -> bool {
        self.seq == other.seq
    }
}

impl Eq for QueuedJob {}

impl Ord for QueuedJob {
    fn cmp(&self, other: &Self) -> Ordering {
        self.priority
            .cmp(&other.priority)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

impl PartialOrd for QueuedJob {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct Completion {
    generation: u64,
    key: PrefetchKey,
    result: Result<PathBuf, ArtworkFetchErrorKind>,
}

/// Bounded priority queue with one retry and injected-clock rate limiting.
/// All mutating methods are host-thread-only; fetches run on short-lived
/// worker threads and report back through a channel.
pub struct ArtworkPrefetcher {
    fetcher: Arc<dyn ArtworkFetcher>,
    options: PrefetchOptions,
    pending: BinaryHeap<QueuedJob>,
    queued: HashSet<PrefetchKey>,
    inflight: HashMap<PrefetchKey, Arc<AtomicBool>>,
    threads: Vec<JoinHandle<()>>,
    completions: Receiver<Completion>,
    completion_tx: Sender<Completion>,
    events: VecDeque<ArtworkPrefetchEvent>,
    generation: u64,
    seq: u64,
    running: usize,
    completed: usize,
    failed: usize,
    last_dispatch: Option<Instant>,
}

impl ArtworkPrefetcher {
    pub fn new(fetcher: Arc<dyn ArtworkFetcher>) -> Self {
        Self::with_options(fetcher, PrefetchOptions::default())
    }

    pub fn with_options(fetcher: Arc<dyn ArtworkFetcher>, options: PrefetchOptions) -> Self {
        let (completion_tx, completions) = mpsc::channel();
        let options = PrefetchOptions {
            max_concurrency: options.max_concurrency.clamp(1, MAX_CONCURRENCY),
            ..options
        };
        Self {
            fetcher,
            options,
            pending: BinaryHeap::new(),
            queued: HashSet::new(),
            inflight: HashMap::new(),
            threads: Vec::new(),
            completions,
            completion_tx,
            events: VecDeque::new(),
            generation: 0,
            seq: 0,
            running: 0,
            completed: 0,
            failed: 0,
            last_dispatch: None,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Queue one request. Returns false for an in-flight/lower-priority
    /// duplicate or when the queue is full and this request cannot displace
    /// a lower-priority one.
    pub fn request(
        &mut self,
        item_key: impl Into<String>,
        role: ArtworkRole,
        priority: PrefetchPriority,
    ) -> bool {
        let key = PrefetchKey::new(item_key, role);
        if self.inflight.contains_key(&key) {
            return false;
        }
        if let Some(path) = self.fetcher.cached(&key) {
            self.push_event(ArtworkPrefetchEvent::Requested {
                generation: self.generation,
                key: key.clone(),
                priority,
            });
            self.push_event(ArtworkPrefetchEvent::Ready {
                generation: self.generation,
                key,
                path,
            });
            return true;
        }
        let upgrade = self
            .pending
            .iter()
            .find(|job| job.key == key)
            .map(|job| (job.seq, job.priority));
        if let Some((seq, old_priority)) = upgrade {
            if priority <= old_priority {
                return false;
            }
            self.pending = self
                .pending
                .drain()
                .map(|job| {
                    if job.seq == seq {
                        QueuedJob { priority, ..job }
                    } else {
                        job
                    }
                })
                .collect();
            self.push_progress();
            return true;
        }
        if self.pending.len() >= self.options.capacity {
            let Some(lowest) = self
                .pending
                .iter()
                .min()
                .map(|job| (job.seq, job.priority, job.key.clone()))
            else {
                return false;
            };
            if priority <= lowest.1 {
                return false;
            }
            self.pending = self
                .pending
                .drain()
                .filter(|job| job.seq != lowest.0)
                .collect();
            self.queued.remove(&lowest.2);
        }
        self.seq += 1;
        self.queued.insert(key.clone());
        self.pending.push(QueuedJob {
            key,
            priority,
            seq: self.seq,
        });
        self.push_progress();
        true
    }

    /// Feed a viewport/background batch of `(row key, role)` pairs.
    pub fn request_batch<I>(&mut self, batch: I, priority: PrefetchPriority) -> usize
    where
        I: IntoIterator<Item = (String, ArtworkRole)>,
    {
        batch
            .into_iter()
            .filter(|(key, role)| self.request(key.clone(), *role, priority))
            .count()
    }

    /// Start up to the concurrency cap of queued fetches. `now` is the host's
    /// injected clock, used only for rate limiting fetch starts.
    pub fn pump(&mut self, now: Instant) {
        self.drain_completions();
        self.threads.retain(|handle| !handle.is_finished());
        while self.running < self.options.max_concurrency {
            if self
                .last_dispatch
                .is_some_and(|last| now.saturating_duration_since(last) < self.options.min_interval)
            {
                break;
            }
            let Some(job) = self.pending.pop() else {
                break;
            };
            self.queued.remove(&job.key);
            let cancel = Arc::new(AtomicBool::new(false));
            self.inflight.insert(job.key.clone(), Arc::clone(&cancel));
            self.running += 1;
            self.push_event(ArtworkPrefetchEvent::Requested {
                generation: self.generation,
                key: job.key.clone(),
                priority: job.priority,
            });
            let handle = thread::Builder::new()
                .name("nova-artwork-prefetch".into())
                .spawn({
                    let fetcher = Arc::clone(&self.fetcher);
                    let key = job.key.clone();
                    let tx = self.completion_tx.clone();
                    let generation = self.generation;
                    move || {
                        let mut result = fetcher.fetch(&key, &cancel);
                        if matches!(&result, Err(kind) if retryable(*kind))
                            && !cancel.load(AtomicOrdering::Acquire)
                        {
                            result = fetcher.fetch(&key, &cancel);
                        }
                        let _ = tx.send(Completion {
                            generation,
                            key,
                            result,
                        });
                    }
                });
            match handle {
                Ok(handle) => self.threads.push(handle),
                Err(_) => {
                    self.inflight.remove(&job.key);
                    self.running = self.running.saturating_sub(1);
                    self.push_event(ArtworkPrefetchEvent::Failed {
                        generation: self.generation,
                        key: job.key,
                        class: ArtworkFetchErrorKind::Busy,
                    });
                    self.failed += 1;
                }
            }
            self.last_dispatch = Some(now);
            self.push_progress();
        }
    }

    /// Drain completion messages and queued host events. Call from the host
    /// loop (or before `pump`) so running slots are released.
    pub fn drain_events(&mut self) -> Vec<ArtworkPrefetchEvent> {
        self.drain_completions();
        self.threads.retain(|handle| !handle.is_finished());
        self.events.drain(..).collect()
    }

    /// View-change boundary: drop pending work, cancel in-flight fetches and
    /// invalidate their results. Idempotent.
    pub fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        for cancel in self.inflight.values() {
            cancel.store(true, AtomicOrdering::Release);
        }
        self.inflight.clear();
        self.pending.clear();
        self.queued.clear();
        self.completed = 0;
        self.failed = 0;
        self.events.clear();
        self.push_progress();
    }

    fn drain_completions(&mut self) {
        while let Ok(done) = self.completions.try_recv() {
            self.inflight.remove(&done.key);
            self.running = self.running.saturating_sub(1);
            if done.generation != self.generation {
                continue;
            }
            match done.result {
                Ok(path) => {
                    self.completed += 1;
                    self.push_event(ArtworkPrefetchEvent::Ready {
                        generation: done.generation,
                        key: done.key,
                        path,
                    });
                }
                Err(class) => {
                    self.failed += 1;
                    self.push_event(ArtworkPrefetchEvent::Failed {
                        generation: done.generation,
                        key: done.key,
                        class,
                    });
                }
            }
            self.push_progress();
        }
    }

    fn push_event(&mut self, event: ArtworkPrefetchEvent) {
        // shortcut: oldest events are dropped when the host does not drain;
        // add backpressure if losing progress notices matters.
        if self.events.len() >= EVENT_CAPACITY {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }

    fn push_progress(&mut self) {
        self.push_event(ArtworkPrefetchEvent::Progress(PrefetchProgress {
            generation: self.generation,
            queued: self.pending.len(),
            running: self.running,
            completed: self.completed,
            failed: self.failed,
        }));
    }
}

fn retryable(class: ArtworkFetchErrorKind) -> bool {
    matches!(
        class,
        ArtworkFetchErrorKind::Network
            | ArtworkFetchErrorKind::Status
            | ArtworkFetchErrorKind::Busy
    )
}

impl Drop for ArtworkPrefetcher {
    fn drop(&mut self) {
        for cancel in self.inflight.values() {
            cancel.store(true, AtomicOrdering::Release);
        }
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    type FetchResult = Result<PathBuf, ArtworkFetchErrorKind>;

    fn key(id: &str) -> PrefetchKey {
        PrefetchKey::new(id, ArtworkRole::Poster)
    }

    fn path(id: &str) -> PathBuf {
        PathBuf::from(format!("cache/{id}.png"))
    }

    #[derive(Default)]
    struct FakeState {
        calls: Vec<PrefetchKey>,
        cache: HashMap<PrefetchKey, PathBuf>,
        outcomes: HashMap<PrefetchKey, VecDeque<FetchResult>>,
        active: usize,
        max_active: usize,
    }

    struct FakeFetcher {
        state: Mutex<FakeState>,
        release: Arc<AtomicBool>,
    }

    impl FakeFetcher {
        fn new() -> Self {
            Self {
                state: Mutex::new(FakeState::default()),
                release: Arc::new(AtomicBool::new(true)),
            }
        }

        fn gated() -> Self {
            Self {
                state: Mutex::new(FakeState::default()),
                release: Arc::new(AtomicBool::new(false)),
            }
        }

        fn cached(mut self, key: PrefetchKey, path: PathBuf) -> Self {
            self.state.get_mut().unwrap().cache.insert(key, path);
            self
        }

        fn outcomes(mut self, key: PrefetchKey, results: Vec<FetchResult>) -> Self {
            self.state
                .get_mut()
                .unwrap()
                .outcomes
                .insert(key, VecDeque::from(results));
            self
        }

        fn calls(&self) -> Vec<PrefetchKey> {
            self.state.lock().unwrap().calls.clone()
        }

        fn calls_for(&self, key: &PrefetchKey) -> usize {
            self.state
                .lock()
                .unwrap()
                .calls
                .iter()
                .filter(|call| *call == key)
                .count()
        }

        fn max_active(&self) -> usize {
            self.state.lock().unwrap().max_active
        }

        fn active(&self) -> usize {
            self.state.lock().unwrap().active
        }

        fn release(&self) {
            self.release.store(true, AtomicOrdering::Release);
        }
    }

    impl ArtworkFetcher for FakeFetcher {
        fn cached(&self, key: &PrefetchKey) -> Option<PathBuf> {
            self.state.lock().unwrap().cache.get(key).cloned()
        }

        fn fetch(&self, key: &PrefetchKey, cancel: &AtomicBool) -> FetchResult {
            {
                let mut state = self.state.lock().unwrap();
                state.calls.push(key.clone());
                state.active += 1;
                state.max_active = state.max_active.max(state.active);
            }
            while !self.release.load(AtomicOrdering::Acquire)
                && !cancel.load(AtomicOrdering::Acquire)
            {
                thread::yield_now();
            }
            let mut state = self.state.lock().unwrap();
            state.active -= 1;
            match state.outcomes.get_mut(key).and_then(VecDeque::pop_front) {
                Some(result) => result,
                None => Ok(path(&key.item_key)),
            }
        }
    }

    fn options(capacity: usize, max_concurrency: usize) -> PrefetchOptions {
        PrefetchOptions {
            capacity,
            max_concurrency,
            min_interval: Duration::ZERO,
        }
    }

    fn wait_calls(
        prefetch: &mut ArtworkPrefetcher,
        fetcher: &FakeFetcher,
        now: Instant,
        count: usize,
    ) -> Vec<ArtworkPrefetchEvent> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut events = Vec::new();
        while fetcher.calls().len() < count && Instant::now() < deadline {
            prefetch.pump(now);
            events.extend(prefetch.drain_events());
            thread::yield_now();
        }
        assert!(
            fetcher.calls().len() >= count,
            "only {} of {count} fetches started",
            fetcher.calls().len()
        );
        events
    }

    fn wait_ready(
        prefetch: &mut ArtworkPrefetcher,
        now: Instant,
        count: usize,
    ) -> Vec<ArtworkPrefetchEvent> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut events = Vec::new();
        let mut ready = 0;
        while ready < count && Instant::now() < deadline {
            prefetch.pump(now);
            events.extend(prefetch.drain_events());
            ready = events
                .iter()
                .filter(|event| matches!(event, ArtworkPrefetchEvent::Ready { .. }))
                .count();
            thread::yield_now();
        }
        assert!(
            ready >= count,
            "only {ready} of {count} results arrived; events={events:?}"
        );
        events
    }

    fn wait_inactive(fetcher: &FakeFetcher) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while fetcher.active() > 0 && Instant::now() < deadline {
            thread::yield_now();
        }
        assert_eq!(fetcher.active(), 0);
    }

    #[test]
    fn priority_ordering_runs_selection_then_viewport_then_background() {
        let fetcher = Arc::new(FakeFetcher::new());
        let mut prefetch = ArtworkPrefetcher::with_options(fetcher.clone(), options(8, 1));
        let now = Instant::now();
        prefetch.request("bg", ArtworkRole::Poster, PrefetchPriority::Background);
        prefetch.request("vp", ArtworkRole::Poster, PrefetchPriority::Viewport);
        prefetch.request("sel", ArtworkRole::Poster, PrefetchPriority::Selection);

        wait_ready(&mut prefetch, now, 3);
        assert_eq!(fetcher.calls(), vec![key("sel"), key("vp"), key("bg")]);
    }

    #[test]
    fn duplicate_requests_merge_and_upgrade_priority() {
        let fetcher = Arc::new(FakeFetcher::new());
        let mut prefetch = ArtworkPrefetcher::with_options(fetcher.clone(), options(8, 1));
        assert!(prefetch.request("same", ArtworkRole::Poster, PrefetchPriority::Background));
        assert!(prefetch.request("same", ArtworkRole::Poster, PrefetchPriority::Selection));
        assert_eq!(
            prefetch.request_batch(
                vec![("same".into(), ArtworkRole::Poster)],
                PrefetchPriority::Viewport
            ),
            0
        );

        let events = wait_ready(&mut prefetch, Instant::now(), 1);
        let requests: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ArtworkPrefetchEvent::Requested { priority, .. } => Some(*priority),
                _ => None,
            })
            .collect();
        assert_eq!(requests, vec![PrefetchPriority::Selection]);
        assert_eq!(fetcher.calls(), vec![key("same")]);
    }

    #[test]
    fn clear_cancels_inflight_and_drops_pending() {
        let fetcher = Arc::new(FakeFetcher::gated());
        let mut prefetch = ArtworkPrefetcher::with_options(fetcher.clone(), options(8, 1));
        let now = Instant::now();
        prefetch.request("running", ArtworkRole::Poster, PrefetchPriority::Selection);
        prefetch.request("waiting", ArtworkRole::Poster, PrefetchPriority::Viewport);
        wait_calls(&mut prefetch, &fetcher, now, 1);

        prefetch.clear();
        assert_eq!(prefetch.generation(), 1);
        fetcher.release();
        wait_inactive(&fetcher);
        let events = prefetch.drain_events();
        assert!(!events.iter().any(|event| matches!(
            event,
            ArtworkPrefetchEvent::Ready { .. } | ArtworkPrefetchEvent::Failed { .. }
        )));
        assert_eq!(fetcher.calls(), vec![key("running")]);

        prefetch.request("fresh", ArtworkRole::Poster, PrefetchPriority::Selection);
        let events = wait_ready(&mut prefetch, now, 1);
        assert!(events.iter().any(|event| matches!(
            event,
            ArtworkPrefetchEvent::Ready {
                generation: 1,
                key: ready_key,
                ..
            } if ready_key == &key("fresh")
        )));
    }

    #[test]
    fn stale_generation_completion_is_rejected() {
        let fetcher = Arc::new(FakeFetcher::gated());
        let mut prefetch = ArtworkPrefetcher::with_options(fetcher.clone(), options(8, 1));
        let now = Instant::now();
        prefetch.request("old", ArtworkRole::Poster, PrefetchPriority::Selection);
        wait_calls(&mut prefetch, &fetcher, now, 1);
        let generation = prefetch.generation();

        prefetch.clear();
        fetcher.release();
        wait_inactive(&fetcher);
        let events = prefetch.drain_events();
        assert!(events.iter().all(|event| !matches!(
            event,
            ArtworkPrefetchEvent::Ready { generation: g, .. } if *g == generation
        )));
        assert!(!events
            .iter()
            .any(|event| matches!(event, ArtworkPrefetchEvent::Ready { .. })));
    }

    #[test]
    fn concurrency_is_capped_at_two() {
        let fetcher = Arc::new(FakeFetcher::gated());
        let mut prefetch = ArtworkPrefetcher::with_options(fetcher.clone(), options(8, 8));
        let now = Instant::now();
        prefetch.request_batch(
            (0..4)
                .map(|id| (format!("item-{id}"), ArtworkRole::Poster))
                .collect::<Vec<_>>(),
            PrefetchPriority::Viewport,
        );
        wait_calls(&mut prefetch, &fetcher, now, 2);
        assert_eq!(fetcher.max_active(), 2);
        prefetch.pump(now);
        assert_eq!(fetcher.calls().len(), 2);

        fetcher.release();
        wait_ready(&mut prefetch, now, 4);
        assert_eq!(fetcher.calls().len(), 4);
        assert_eq!(fetcher.max_active(), 2);
    }

    #[test]
    fn cache_hit_short_circuits_the_fetcher() {
        let fetcher = Arc::new(FakeFetcher::new().cached(key("cached"), path("cached")));
        let mut prefetch = ArtworkPrefetcher::with_options(fetcher.clone(), options(8, 1));
        assert!(prefetch.request("cached", ArtworkRole::Poster, PrefetchPriority::Viewport));
        let events = prefetch.drain_events();
        assert!(events.iter().any(|event| matches!(
            event,
            ArtworkPrefetchEvent::Ready {
                key: ready_key,
                path: ready_path,
                ..
            } if ready_key == &key("cached") && ready_path == &path("cached")
        )));
        prefetch.pump(Instant::now());
        assert!(fetcher.calls().is_empty());
    }

    #[test]
    fn rate_limit_uses_injected_time() {
        let fetcher = Arc::new(FakeFetcher::new());
        let mut prefetch = ArtworkPrefetcher::with_options(
            fetcher.clone(),
            PrefetchOptions {
                capacity: 8,
                max_concurrency: 1,
                min_interval: Duration::from_millis(250),
            },
        );
        let start = Instant::now();
        for id in 0..3 {
            prefetch.request(
                format!("item-{id}"),
                ArtworkRole::Poster,
                PrefetchPriority::Viewport,
            );
        }

        wait_calls(&mut prefetch, &fetcher, start, 1);
        prefetch.pump(start + Duration::from_millis(100));
        assert_eq!(fetcher.calls().len(), 1);
        wait_calls(
            &mut prefetch,
            &fetcher,
            start + Duration::from_millis(250),
            2,
        );
        wait_calls(
            &mut prefetch,
            &fetcher,
            start + Duration::from_millis(500),
            3,
        );
        prefetch.pump(start + Duration::from_millis(750));
        assert_eq!(fetcher.calls().len(), 3);
    }

    #[test]
    fn retryable_failures_get_one_retry_and_permanent_ones_do_not() {
        let fetcher = Arc::new(
            FakeFetcher::new()
                .outcomes(
                    key("flaky"),
                    vec![Err(ArtworkFetchErrorKind::Network), Ok(path("flaky"))],
                )
                .outcomes(key("broken"), vec![Err(ArtworkFetchErrorKind::Decode)]),
        );
        let mut prefetch = ArtworkPrefetcher::with_options(fetcher.clone(), options(8, 1));
        let now = Instant::now();
        prefetch.request("flaky", ArtworkRole::Poster, PrefetchPriority::Selection);
        let events = wait_ready(&mut prefetch, now, 1);
        assert!(events.iter().any(|event| matches!(
            event,
            ArtworkPrefetchEvent::Ready {
                key: ready_key, ..
            } if ready_key == &key("flaky")
        )));
        assert_eq!(fetcher.calls_for(&key("flaky")), 2);

        prefetch.request("broken", ArtworkRole::Poster, PrefetchPriority::Selection);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut failed = false;
        while !failed && Instant::now() < deadline {
            prefetch.pump(now);
            let events = prefetch.drain_events();
            failed = events.iter().any(|event| {
                matches!(
                    event,
                    ArtworkPrefetchEvent::Failed {
                        key: failed_key,
                        class,
                        ..
                    } if failed_key == &key("broken")
                        && *class == ArtworkFetchErrorKind::Decode
                )
            });
            thread::yield_now();
        }
        assert!(failed);
        assert_eq!(fetcher.calls_for(&key("broken")), 1);
    }

    #[test]
    fn queue_is_bounded_and_high_priority_displaces_low_priority() {
        let fetcher = Arc::new(FakeFetcher::new());
        let mut prefetch = ArtworkPrefetcher::with_options(fetcher.clone(), options(2, 1));
        let now = Instant::now();
        for id in 0..2 {
            prefetch.request(
                format!("bg-{id}"),
                ArtworkRole::Poster,
                PrefetchPriority::Background,
            );
        }
        assert!(!prefetch.request("bg-2", ArtworkRole::Poster, PrefetchPriority::Background));
        assert!(prefetch.request("sel", ArtworkRole::Poster, PrefetchPriority::Selection));

        wait_ready(&mut prefetch, now, 2);
        prefetch.pump(now);
        assert_eq!(fetcher.calls().len(), 2);
        assert_eq!(fetcher.calls()[0], key("sel"));
        assert!(fetcher
            .calls()
            .iter()
            .any(|call| call.item_key.starts_with("bg-")));
    }
}

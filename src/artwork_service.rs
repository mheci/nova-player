//! UI-free artwork service facade.
//!
//! Combines the chooser's candidate collection, the prefetch priority queue,
//! the bounded fetch service and the filesystem cache behind one host-facing
//! API. Mutating methods are host-thread-only; fetching runs on the internal
//! worker pools. No GPUI type is held here, and no API key, token or raw
//! provider response is stored: URLs come from the validated
//! [`crate::artwork_bridge::ImageUrlPolicy`] and plans carry only an HTTPS path
//! plus a cache key. Concurrency and pacing are inherited from
//! [`PrefetchOptions`] and the fetch service worker pool.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::artwork::ArtworkCache;
use crate::artwork_bridge::ArtworkRole;
use crate::artwork_chooser::{ArtworkCandidate, ArtworkChooser, ArtworkPlan, ChooserInput};
use crate::artwork_fetch::{ArtworkFetchErrorKind, ArtworkFetchRequest, ArtworkFetchService};
use crate::artwork_prefetch::{
    ArtworkFetcher as PrefetchFetcher, ArtworkPrefetchEvent, ArtworkPrefetcher, PrefetchKey,
    PrefetchOptions, PrefetchPriority,
};
use crate::library::LibraryItem;
use crate::metadata::ProviderMetadata;

const MAX_DOWNLOAD_BYTES: usize = 4 * 1024 * 1024;

/// Input for one item whose artwork candidates should be collected. `key` is
/// the stable row key the library/prefetch layer uses; the remaining fields
/// mirror [`ChooserInput`].
pub struct ArtworkServiceItem<'a> {
    pub key: String,
    pub item: &'a LibraryItem,
    pub provider: Option<&'a ProviderMetadata>,
    pub policy: Option<&'a crate::artwork_bridge::ImageUrlPolicy>,
    pub roots: &'a [PathBuf],
}

/// Executes a plan produced by the chooser. `None` means the plan needs no
/// cache file (a `SetLocalArtwork` write belongs to the metadata layer, and
/// `Clear` removes nothing from the cache).
pub trait ArtworkDownloader: Send + Sync + 'static {
    fn download(
        &self,
        plan: &ArtworkPlan,
        cancel: &AtomicBool,
    ) -> Result<Option<PathBuf>, ArtworkFetchErrorKind>;

    /// Release any worker pool owned by the downloader. Idempotent.
    fn shutdown(&self) {}
}

/// Production plan executor over the validated fetch service and cache.
pub struct ServiceArtworkDownloader {
    cache: ArtworkCache,
    fetcher: ArtworkFetchService,
    max_bytes: usize,
}

impl ServiceArtworkDownloader {
    pub fn new(cache: ArtworkCache) -> Self {
        Self {
            fetcher: ArtworkFetchService::new(cache.clone()),
            cache,
            max_bytes: MAX_DOWNLOAD_BYTES,
        }
    }
}

impl ArtworkDownloader for ServiceArtworkDownloader {
    fn download(
        &self,
        plan: &ArtworkPlan,
        cancel: &AtomicBool,
    ) -> Result<Option<PathBuf>, ArtworkFetchErrorKind> {
        match plan {
            ArtworkPlan::Download { url, key, .. } => {
                let ticket = self
                    .fetcher
                    .request(ArtworkFetchRequest::new(
                        url.clone(),
                        key.clone(),
                        self.max_bytes,
                    ))
                    .map_err(|error| error.kind)?;
                if cancel.load(Ordering::Acquire) {
                    ticket.cancel();
                }
                ticket.wait().map(Some).map_err(|error| error.kind)
            }
            ArtworkPlan::CopyLocal { path, key, .. } => {
                if cancel.load(Ordering::Acquire) {
                    return Err(ArtworkFetchErrorKind::Cancelled);
                }
                let bytes = fs::read(path).map_err(|_| ArtworkFetchErrorKind::Decode)?;
                self.cache
                    .store(key, &bytes)
                    .map(Some)
                    .map_err(|_| ArtworkFetchErrorKind::Decode)
            }
            ArtworkPlan::SetLocalArtwork { path, .. } => Ok(path.is_file().then_some(path.clone())),
            ArtworkPlan::Clear { .. } => Ok(None),
        }
    }

    fn shutdown(&self) {
        self.fetcher.shutdown();
    }
}

/// Prefetch adapter over `artwork_fetch`. Resolves a `PrefetchKey` to the
/// active chooser plan and delegates the byte work to an [`ArtworkDownloader`].
pub struct ArtworkFetcher {
    plans: Arc<Mutex<HashMap<PrefetchKey, ArtworkPlan>>>,
    cache: ArtworkCache,
    downloader: Arc<dyn ArtworkDownloader>,
}

impl ArtworkFetcher {
    pub fn new(
        plans: Arc<Mutex<HashMap<PrefetchKey, ArtworkPlan>>>,
        cache: ArtworkCache,
        downloader: Arc<dyn ArtworkDownloader>,
    ) -> Self {
        Self {
            plans,
            cache,
            downloader,
        }
    }
}

impl PrefetchFetcher for ArtworkFetcher {
    fn cached(&self, key: &PrefetchKey) -> Option<PathBuf> {
        let plan = self
            .plans
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(key)
            .cloned()?;
        cache_path_for(&plan, &self.cache)
    }

    fn fetch(
        &self,
        key: &PrefetchKey,
        cancel: &AtomicBool,
    ) -> Result<PathBuf, ArtworkFetchErrorKind> {
        let plan = self
            .plans
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(key)
            .cloned()
            .ok_or(ArtworkFetchErrorKind::InvalidUrl)?;
        self.downloader
            .download(&plan, cancel)?
            .ok_or(ArtworkFetchErrorKind::InvalidUrl)
    }
}

fn cache_path_for(plan: &ArtworkPlan, cache: &ArtworkCache) -> Option<PathBuf> {
    match plan {
        ArtworkPlan::Download { key, .. } => cache.get(key).ok().flatten(),
        ArtworkPlan::CopyLocal { path, key, .. } => {
            if path.is_file() {
                Some(path.clone())
            } else {
                cache.get(key).ok().flatten()
            }
        }
        ArtworkPlan::SetLocalArtwork { path, .. } => path.is_file().then_some(path.clone()),
        ArtworkPlan::Clear { .. } => None,
    }
}

/// Coordinates candidate choice and background artwork fetching. The plan map
/// is shared with the fetch adapter so a manual choice takes effect for work
/// already queued at the old priority.
pub struct ArtworkService {
    cache: ArtworkCache,
    chooser: ArtworkChooser,
    active_key: Option<String>,
    plans: Arc<Mutex<HashMap<PrefetchKey, ArtworkPlan>>>,
    prefetch: ArtworkPrefetcher,
    downloader: Arc<dyn ArtworkDownloader>,
    shutdown: bool,
}

impl ArtworkService {
    /// Build with production fetch/cache adapters and default pacing.
    pub fn new(cache: ArtworkCache) -> Self {
        Self::with_adapters(
            cache.clone(),
            None,
            Some(Arc::new(ServiceArtworkDownloader::new(cache))),
            PrefetchOptions::default(),
        )
    }

    /// Build with an injected prefetch fetcher, downloader and pacing. Tests
    /// supply fakes so no network is touched.
    pub fn with_adapters(
        cache: ArtworkCache,
        fetcher: Option<Arc<dyn PrefetchFetcher>>,
        downloader: Option<Arc<dyn ArtworkDownloader>>,
        options: PrefetchOptions,
    ) -> Self {
        let plans = Arc::new(Mutex::new(HashMap::new()));
        let downloader =
            downloader.unwrap_or_else(|| Arc::new(ServiceArtworkDownloader::new(cache.clone())));
        let fetcher = fetcher.unwrap_or_else(|| {
            Arc::new(ArtworkFetcher::new(
                Arc::clone(&plans),
                cache.clone(),
                Arc::clone(&downloader),
            ))
        });
        Self {
            cache,
            chooser: ArtworkChooser::default(),
            active_key: None,
            plans,
            prefetch: ArtworkPrefetcher::with_options(fetcher, options),
            downloader,
            shutdown: false,
        }
    }

    /// Collect the item's candidates for every role and return one role's
    /// list. Collection invalidates the previous item's selection and lock.
    pub fn candidates(
        &mut self,
        item: &ArtworkServiceItem<'_>,
        role: ArtworkRole,
    ) -> Vec<ArtworkCandidate> {
        let key = item.key.clone();
        let input = ChooserInput {
            item: item.item,
            provider: item.provider,
            policy: item.policy,
            cache: &self.cache,
            roots: item.roots,
        };
        self.chooser.collect(&input);
        self.active_key = Some(key.clone());
        self.sync_plans(&key);
        self.chooser.candidates(role).to_vec()
    }

    /// Make a collected candidate the locked choice.
    pub fn choose(&mut self, role: ArtworkRole, id: &str) -> Result<(), String> {
        self.chooser.choose(role, id)?;
        self.sync_active();
        Ok(())
    }

    pub fn lock(&mut self, role: ArtworkRole) {
        self.chooser.lock(role);
    }

    /// Drop the role's selection and lock; its candidates remain available.
    pub fn clear(&mut self, role: ArtworkRole) {
        self.chooser.clear(role);
        self.sync_active();
    }

    /// Enrichment entry point: select the best candidate unless locked.
    pub fn auto_select(&mut self, role: ArtworkRole) -> bool {
        let changed = self.chooser.auto_select(role);
        if changed {
            self.sync_active();
        }
        changed
    }

    pub fn selection(&self, role: ArtworkRole) -> Option<&ArtworkCandidate> {
        self.chooser.selection(role)
    }

    pub fn is_locked(&self, role: ArtworkRole) -> bool {
        self.chooser.is_locked(role)
    }

    pub fn prefetch<I>(&mut self, keys: I, priority: PrefetchPriority) -> usize
    where
        I: IntoIterator<Item = (String, ArtworkRole)>,
    {
        if self.shutdown {
            return 0;
        }
        self.prefetch.request_batch(keys, priority)
    }

    /// Queue visible rows at viewport priority.
    pub fn prefetch_viewport<I>(&mut self, keys: I) -> usize
    where
        I: IntoIterator<Item = (String, ArtworkRole)>,
    {
        self.prefetch(keys, PrefetchPriority::Viewport)
    }

    /// View-change boundary: bump the generation so late results from the
    /// previous view are discarded, then submit the new visible set.
    pub fn set_viewport<I>(&mut self, keys: I) -> usize
    where
        I: IntoIterator<Item = (String, ArtworkRole)>,
    {
        if self.shutdown {
            return 0;
        }
        self.prefetch.clear();
        self.prefetch_viewport(keys)
    }

    /// Pump queued work and drain notices. Call from the host event loop.
    pub fn poll(&mut self) -> Vec<ArtworkPrefetchEvent> {
        self.prefetch.pump(Instant::now());
        self.prefetch.drain_events()
    }

    /// Resolve a prefetch key to an existing local file or cached thumbnail
    /// without requesting anything.
    pub fn cached_path(&self, key: &PrefetchKey) -> Option<PathBuf> {
        let plan = self
            .plans
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(key)
            .cloned()?;
        cache_path_for(&plan, &self.cache)
    }

    pub fn generation(&self) -> u64 {
        self.prefetch.generation()
    }

    /// Cancel prefetch work and release the fetch pool. Idempotent.
    pub fn shutdown(&mut self) {
        if self.shutdown {
            return;
        }
        self.shutdown = true;
        self.prefetch.clear();
        self.downloader.shutdown();
    }

    fn sync_active(&self) {
        if let Some(key) = &self.active_key {
            self.sync_plans(key);
        }
    }

    fn sync_plans(&self, key: &str) {
        let mut plans = self.plans.lock().unwrap_or_else(|error| error.into_inner());
        for role in ArtworkRole::ALL {
            let prefetch_key = PrefetchKey::new(key, role);
            if let Some(plan) = self.chooser.plan(role) {
                plans.insert(prefetch_key, plan);
            } else {
                plans.remove(&prefetch_key);
            }
        }
    }
}

impl Drop for ArtworkService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artwork_bridge::{provider_cache_key, ImageUrlPolicy};
    use crate::artwork_chooser::{CandidateSource, MAX_CANDIDATES_PER_ROLE};
    use crate::library::{LocalMetadata, MediaKind, SidecarContext};
    use crate::metadata::tmdb::ImageConfiguration;
    use crate::metadata::{ExternalId, MediaKind as ProviderKind, ProviderId};
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::atomic::AtomicU64;
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "nova-artwork-service-{label}-{}-{id}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, b"image").unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn item(path: &Path, artwork: Vec<PathBuf>, ids: Vec<(String, String)>) -> LibraryItem {
        LibraryItem {
            path: path.to_path_buf(),
            kind: MediaKind::Movie,
            metadata: LocalMetadata {
                artwork,
                provider_ids: ids,
                ..Default::default()
            },
            metadata_issue: None,
            sidecars: SidecarContext::default(),
        }
    }

    fn provider() -> ProviderMetadata {
        ProviderMetadata {
            external_id: ExternalId::new(ProviderId::Tmdb, ProviderKind::Movie, "603"),
            title: None,
            original_title: None,
            year: None,
            overview: None,
            genres: Vec::new(),
            poster_path: Some("/matrix.jpg".into()),
            backdrop_path: Some("/matrix-backdrop.jpg".into()),
        }
    }

    fn policy() -> ImageUrlPolicy {
        ImageUrlPolicy::from_tmdb(&ImageConfiguration {
            base_url: "http://image.tmdb.org/t/p/".into(),
            secure_base_url: "https://image.tmdb.org/t/p/".into(),
            poster_sizes: vec!["w92".into(), "w342".into(), "w500".into()],
            backdrop_sizes: vec!["w300".into(), "w780".into()],
        })
        .unwrap()
    }

    fn service_item<'a>(
        key: &str,
        item: &'a LibraryItem,
        provider: Option<&'a ProviderMetadata>,
        policy: Option<&'a ImageUrlPolicy>,
        roots: &'a [PathBuf],
    ) -> ArtworkServiceItem<'a> {
        ArtworkServiceItem {
            key: key.to_owned(),
            item,
            provider,
            policy,
            roots,
        }
    }

    type FetchResult = Result<PathBuf, ArtworkFetchErrorKind>;

    #[derive(Default)]
    struct FakeState {
        calls: Vec<PrefetchKey>,
        cache: HashMap<PrefetchKey, PathBuf>,
        outcomes: HashMap<PrefetchKey, VecDeque<FetchResult>>,
        active: usize,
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

        fn active(&self) -> usize {
            self.state.lock().unwrap().active
        }

        fn release(&self) {
            self.release.store(true, Ordering::Release);
        }
    }

    impl PrefetchFetcher for FakeFetcher {
        fn cached(&self, key: &PrefetchKey) -> Option<PathBuf> {
            self.state.lock().unwrap().cache.get(key).cloned()
        }

        fn fetch(&self, key: &PrefetchKey, cancel: &AtomicBool) -> FetchResult {
            {
                let mut state = self.state.lock().unwrap();
                state.calls.push(key.clone());
                state.active += 1;
            }
            while !self.release.load(Ordering::Acquire) && !cancel.load(Ordering::Acquire) {
                thread::yield_now();
            }
            let mut state = self.state.lock().unwrap();
            state.active -= 1;
            state
                .outcomes
                .get_mut(key)
                .and_then(VecDeque::pop_front)
                .unwrap_or(Ok(PathBuf::from(format!("cache/{}.png", key.item_key))))
        }
    }

    struct FakeDownloader {
        plans: Mutex<Vec<ArtworkPlan>>,
        result: FetchResult,
    }

    impl FakeDownloader {
        fn new(result: FetchResult) -> Self {
            Self {
                plans: Mutex::new(Vec::new()),
                result,
            }
        }

        fn plans(&self) -> Vec<ArtworkPlan> {
            self.plans.lock().unwrap().clone()
        }
    }

    impl ArtworkDownloader for FakeDownloader {
        fn download(
            &self,
            plan: &ArtworkPlan,
            _cancel: &AtomicBool,
        ) -> Result<Option<PathBuf>, ArtworkFetchErrorKind> {
            self.plans.lock().unwrap().push(plan.clone());
            self.result.clone().map(Some)
        }
    }

    fn options() -> PrefetchOptions {
        PrefetchOptions {
            capacity: 8,
            max_concurrency: 1,
            min_interval: Duration::ZERO,
        }
    }

    fn wait_calls(
        service: &mut ArtworkService,
        fetcher: &FakeFetcher,
        count: usize,
    ) -> Vec<ArtworkPrefetchEvent> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut events = Vec::new();
        while fetcher.calls().len() < count && Instant::now() < deadline {
            events.extend(service.poll());
            thread::yield_now();
        }
        assert!(
            fetcher.calls().len() >= count,
            "only {} of {count} fetches started",
            fetcher.calls().len()
        );
        events
    }

    fn wait_ready(service: &mut ArtworkService, count: usize) -> Vec<ArtworkPrefetchEvent> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut events = Vec::new();
        let mut ready = 0;
        while ready < count && Instant::now() < deadline {
            events.extend(service.poll());
            ready = events
                .iter()
                .filter(|event| matches!(event, ArtworkPrefetchEvent::Ready { .. }))
                .count();
            thread::yield_now();
        }
        assert!(ready >= count, "only {ready} of {count} results arrived");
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
    fn candidates_are_collected_per_role_and_registered() {
        let temp = TempDir::new("candidates");
        let media = temp.write("Movie.mkv");
        temp.write("Movie-poster.jpg");
        temp.write("poster.jpg");
        let item = item(&media, vec![], vec![]);
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let fetcher = Arc::new(FakeFetcher::new());
        let mut service = ArtworkService::with_adapters(cache, Some(fetcher), None, options());

        let candidates = service.candidates(
            &service_item("movie", &item, None, None, std::slice::from_ref(&temp.0)),
            ArtworkRole::Poster,
        );
        assert_eq!(
            candidates.iter().map(|c| c.source).collect::<Vec<_>>(),
            vec![CandidateSource::Sidecar, CandidateSource::Sidecar]
        );
        assert!(candidates.len() <= MAX_CANDIDATES_PER_ROLE);
        assert_eq!(
            service.cached_path(&PrefetchKey::new("movie", ArtworkRole::Poster)),
            Some(temp.0.join("Movie-poster.jpg"))
        );
    }

    #[test]
    fn choose_lock_and_clear_update_the_active_plan() {
        let temp = TempDir::new("choose");
        let media = temp.write("Movie.mkv");
        let first = temp.write("Movie-poster.jpg");
        let second = temp.write("poster.jpg");
        let item = item(&media, vec![], vec![]);
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let mut service = ArtworkService::with_adapters(
            cache,
            Some(Arc::new(FakeFetcher::new())),
            None,
            options(),
        );

        let candidates = service.candidates(
            &service_item("movie", &item, None, None, std::slice::from_ref(&temp.0)),
            ArtworkRole::Poster,
        );
        assert_eq!(
            service.cached_path(&PrefetchKey::new("movie", ArtworkRole::Poster)),
            Some(first.clone())
        );

        service
            .choose(ArtworkRole::Poster, &candidates[1].id)
            .unwrap();
        assert_eq!(
            service.selection(ArtworkRole::Poster).unwrap().id,
            candidates[1].id
        );
        assert!(service.is_locked(ArtworkRole::Poster));
        assert_eq!(
            service.cached_path(&PrefetchKey::new("movie", ArtworkRole::Poster)),
            Some(second.clone())
        );
        assert!(!service.auto_select(ArtworkRole::Poster));

        service.clear(ArtworkRole::Poster);
        assert!(service.selection(ArtworkRole::Poster).is_none());
        assert!(!service.is_locked(ArtworkRole::Poster));
        assert_eq!(
            service.cached_path(&PrefetchKey::new("movie", ArtworkRole::Poster)),
            Some(first)
        );
    }

    #[test]
    fn viewport_prefetch_runs_selection_before_background() {
        let temp = TempDir::new("priority");
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let fetcher = Arc::new(FakeFetcher::new());
        let mut service =
            ArtworkService::with_adapters(cache, Some(fetcher.clone()), None, options());
        service.prefetch(
            vec![("bg".into(), ArtworkRole::Poster)],
            PrefetchPriority::Background,
        );
        service.prefetch(
            vec![("vp".into(), ArtworkRole::Poster)],
            PrefetchPriority::Viewport,
        );
        service.prefetch(
            vec![("sel".into(), ArtworkRole::Poster)],
            PrefetchPriority::Selection,
        );

        wait_ready(&mut service, 3);
        assert_eq!(
            fetcher.calls(),
            vec![
                PrefetchKey::new("sel", ArtworkRole::Poster),
                PrefetchKey::new("vp", ArtworkRole::Poster),
                PrefetchKey::new("bg", ArtworkRole::Poster),
            ]
        );
    }

    #[test]
    fn ready_events_and_cache_hits_are_reported() {
        let temp = TempDir::new("ready");
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let cached = PrefetchKey::new("hit", ArtworkRole::Poster);
        let cached_path = PathBuf::from("cache/hit.png");
        let fetcher = Arc::new(FakeFetcher::new().cached(cached, cached_path.clone()));
        let mut service =
            ArtworkService::with_adapters(cache, Some(fetcher.clone()), None, options());

        service.prefetch_viewport(vec![("hit".into(), ArtworkRole::Poster)]);
        let events = service.poll();
        assert!(events.iter().any(|event| matches!(
            event,
            ArtworkPrefetchEvent::Ready { key, path, .. }
                if key == &PrefetchKey::new("hit", ArtworkRole::Poster) && path == &cached_path
        )));
        assert!(fetcher.calls().is_empty());

        service.prefetch_viewport(vec![("fresh".into(), ArtworkRole::Poster)]);
        let events = wait_ready(&mut service, 1);
        assert!(events.iter().any(|event| matches!(
            event,
            ArtworkPrefetchEvent::Ready { key, .. }
                if key == &PrefetchKey::new("fresh", ArtworkRole::Poster)
        )));
        assert_eq!(
            fetcher.calls(),
            vec![PrefetchKey::new("fresh", ArtworkRole::Poster)]
        );
    }

    #[test]
    fn failures_are_reported_as_failed_events() {
        let temp = TempDir::new("failure");
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let fetcher = Arc::new(FakeFetcher::new().outcomes(
            PrefetchKey::new("broken", ArtworkRole::Poster),
            vec![Err(ArtworkFetchErrorKind::Decode)],
        ));
        let mut service = ArtworkService::with_adapters(cache, Some(fetcher), None, options());
        service.prefetch_viewport(vec![("broken".into(), ArtworkRole::Poster)]);

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut failed = false;
        while !failed && Instant::now() < deadline {
            failed = service.poll().iter().any(|event| {
                matches!(
                    event,
                    ArtworkPrefetchEvent::Failed { class, .. }
                        if *class == ArtworkFetchErrorKind::Decode
                )
            });
            thread::yield_now();
        }
        assert!(failed);
    }

    #[test]
    fn view_change_invalidates_stale_generation() {
        let temp = TempDir::new("generation");
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let fetcher = Arc::new(FakeFetcher::gated());
        let mut service =
            ArtworkService::with_adapters(cache, Some(fetcher.clone()), None, options());
        service.prefetch_viewport(vec![("old".into(), ArtworkRole::Poster)]);
        wait_calls(&mut service, &fetcher, 1);
        let stale = service.generation();

        assert_eq!(
            service.set_viewport(vec![("new".into(), ArtworkRole::Poster)]),
            1
        );
        assert_eq!(service.generation(), stale + 1);
        fetcher.release();
        wait_inactive(&fetcher);
        let events = service.poll();
        assert!(!events.iter().any(|event| matches!(
            event,
            ArtworkPrefetchEvent::Ready { .. } | ArtworkPrefetchEvent::Failed { .. }
        )));
        assert_eq!(
            fetcher.calls(),
            vec![PrefetchKey::new("old", ArtworkRole::Poster)]
        );
        wait_ready(&mut service, 1);
    }

    #[test]
    fn shutdown_cancels_work_and_stops_new_requests() {
        let temp = TempDir::new("shutdown");
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let fetcher = Arc::new(FakeFetcher::gated());
        let mut service =
            ArtworkService::with_adapters(cache, Some(fetcher.clone()), None, options());
        service.prefetch_viewport(vec![("running".into(), ArtworkRole::Poster)]);
        wait_calls(&mut service, &fetcher, 1);

        service.shutdown();
        fetcher.release();
        wait_inactive(&fetcher);
        let events = service.poll();
        assert!(!events.iter().any(|event| matches!(
            event,
            ArtworkPrefetchEvent::Ready { .. } | ArtworkPrefetchEvent::Failed { .. }
        )));
        assert_eq!(
            service.prefetch_viewport(vec![("after".into(), ArtworkRole::Poster)]),
            0
        );
        assert_eq!(
            fetcher.calls(),
            vec![PrefetchKey::new("running", ArtworkRole::Poster)]
        );
        service.shutdown();
    }

    #[test]
    fn fetch_adapter_executes_the_registered_chooser_plan() {
        let temp = TempDir::new("adapter");
        let provider = provider();
        let policy = policy();
        let cache = ArtworkCache::new(temp.0.join("cache"));
        let downloader = Arc::new(FakeDownloader::new(Ok(cache.root().join("downloaded.png"))));
        let plans = Arc::new(Mutex::new(HashMap::new()));
        let fetcher = ArtworkFetcher::new(Arc::clone(&plans), cache.clone(), downloader.clone());
        plans.lock().unwrap().insert(
            PrefetchKey::new("movie", ArtworkRole::Poster),
            ArtworkPlan::Download {
                role: ArtworkRole::Poster,
                url: policy.map("/matrix.jpg", ArtworkRole::Poster).unwrap(),
                key: provider_cache_key(&provider.external_id, ArtworkRole::Poster),
            },
        );

        let key = PrefetchKey::new("movie", ArtworkRole::Poster);
        let path = fetcher.fetch(&key, &AtomicBool::new(false)).unwrap();
        assert_eq!(path, cache.root().join("downloaded.png"));
        assert_eq!(
            downloader.plans(),
            vec![ArtworkPlan::Download {
                role: ArtworkRole::Poster,
                url: "https://image.tmdb.org/t/p/w500/matrix.jpg".into(),
                key: provider_cache_key(&provider.external_id, ArtworkRole::Poster),
            }]
        );
        assert!(fetcher.cached(&key).is_none());
    }
}

//! UI-free host that wires library workers to enrichment and artwork.
//!
//! The host owns the shared library DB, an [`EnrichmentService`] built from
//! [`crate::enrichment_prod`] adapters, and an [`ArtworkPrefetcher`]. Library
//! worker events feed the bounded enrichment queue; visible rows feed the
//! artwork queue. Manual matches live in the DB and win over provider search;
//! local metadata is never replaced. No GPUI type, key material or URL is held
//! here: providers and presence are injected boundaries, and artwork paths stay
//! provider-relative until the validated fetch adapter resolves them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::artwork::{ArtworkCache, ArtworkKey};
use crate::artwork_bridge::{provider_cache_key, ArtworkRole, ImageUrlPolicy};
use crate::artwork_fetch::{
    ArtworkFetchError, ArtworkFetchErrorKind, ArtworkFetchRequest, ArtworkFetchService,
};
use crate::artwork_prefetch::{
    ArtworkFetcher as PrefetchFetcher, ArtworkPrefetchEvent, ArtworkPrefetcher, PrefetchOptions,
    PrefetchPriority,
};
use crate::enrichment_prod::LibraryDbEnrichmentStore;
use crate::enrichment_service::{
    ArtworkSink, BridgeArtworkSink, EnqueueError, EnqueueResult, EnrichmentEvent,
    EnrichmentOptions, EnrichmentService, ItemKey, MetadataSearch,
};
use crate::library::LibraryItem;
use crate::library_db::{self, LibraryDb, ManualMatch, ProviderMetadata};
use crate::library_worker::Event as LibraryEvent;
use crate::metadata::{ExternalId, MediaKind as ProviderKind, ProviderId};
use crate::provider_config::{KeyPresenceSource, ProviderConfig};

const MAX_REMEMBERED_ITEMS: usize = 128;
const MAX_PREFETCH_BYTES: usize = 4 * 1024 * 1024;

/// One notice from the host. Enrichment and prefetch events stay distinct so a
/// view change can drop artwork notices without losing metadata results.
#[derive(Debug, Clone, PartialEq)]
pub enum HostEvent {
    Enrichment(EnrichmentEvent),
    Artwork(ArtworkPrefetchEvent),
}

/// Injectable edges. `None` artwork/fetcher means "build the production
/// adapter"; tests supply fakes for all three boundaries. Pacing is inherited
/// from the provider config unless overridden here.
pub struct HostAdapters {
    pub search: Arc<dyn MetadataSearch>,
    pub artwork: Option<Arc<dyn ArtworkSink>>,
    pub fetcher: Option<Arc<dyn PrefetchFetcher>>,
    pub enrichment: EnrichmentOptions,
    pub prefetch: PrefetchOptions,
}

impl HostAdapters {
    pub fn new(search: Arc<dyn MetadataSearch>) -> Self {
        Self {
            search,
            artwork: None,
            fetcher: None,
            enrichment: EnrichmentOptions::default(),
            prefetch: PrefetchOptions::default(),
        }
    }
}

/// Production prefetch edge: resolves an item/role to the active provider row
/// (a manual match selects the row), then fetches through the validated URL
/// policy and cache. No key, URL or response text is stored in the host.
pub struct DbArtworkFetcher {
    db: Arc<Mutex<LibraryDb>>,
    cache: ArtworkCache,
    fetcher: ArtworkFetchService,
    policy: Option<ImageUrlPolicy>,
}

impl DbArtworkFetcher {
    fn new(db: Arc<Mutex<LibraryDb>>, cache: ArtworkCache, policy: Option<ImageUrlPolicy>) -> Self {
        let fetcher = ArtworkFetchService::new(cache.clone());
        Self {
            db,
            cache,
            fetcher,
            policy,
        }
    }

    fn resolve(&self, key: &crate::artwork_prefetch::PrefetchKey) -> Option<(ArtworkKey, String)> {
        let db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        let item_id = db.item_id_for_path(&key.item_key).ok().flatten()?;
        let row = db.active_provider_metadata(item_id).ok().flatten()?;
        let relative = match key.role {
            ArtworkRole::Poster | ArtworkRole::Thumb => row.poster_path.as_deref(),
            ArtworkRole::Fanart => row.backdrop_path.as_deref(),
        }?;
        // Match the cache key used by the enrichment artwork sink so prefetch
        // can reuse a thumbnail that was just downloaded.
        let provider = match row.provider.as_str() {
            "tvdb" => ProviderId::Tvdb,
            _ => ProviderId::Tmdb,
        };
        let kind = match row.kind.as_str() {
            "series" | "episode" => ProviderKind::Tv,
            _ => ProviderKind::Movie,
        };
        let external_id = ExternalId::new(provider, kind, row.provider_id.clone());
        let artwork_key = provider_cache_key(&external_id, key.role);
        let url = self.policy.as_ref()?.map(relative, key.role).ok()?;
        Some((artwork_key, url))
    }
}

impl PrefetchFetcher for DbArtworkFetcher {
    fn cached(&self, key: &crate::artwork_prefetch::PrefetchKey) -> Option<PathBuf> {
        let (artwork_key, _) = self.resolve(key)?;
        self.cache.get(&artwork_key).ok().flatten()
    }

    fn fetch(
        &self,
        key: &crate::artwork_prefetch::PrefetchKey,
        cancel: &AtomicBool,
    ) -> Result<PathBuf, ArtworkFetchErrorKind> {
        let (artwork_key, url) = self.resolve(key).ok_or(ArtworkFetchErrorKind::InvalidUrl)?;
        let ticket = self
            .fetcher
            .request(ArtworkFetchRequest::new(
                url,
                artwork_key,
                MAX_PREFETCH_BYTES,
            ))
            .map_err(fetch_kind)?;
        if cancel.load(Ordering::Acquire) {
            ticket.cancel();
        }
        ticket.wait().map_err(fetch_kind)
    }
}

fn fetch_kind(error: ArtworkFetchError) -> ArtworkFetchErrorKind {
    error.kind
}

/// Coordinates one library database with metadata enrichment and artwork
/// prefetch. Mutating methods are host-thread-only; workers are internal.
pub struct LibraryEnrichmentHost {
    db: Arc<Mutex<LibraryDb>>,
    service: EnrichmentService,
    prefetch: ArtworkPrefetcher,
    items: BTreeMap<ItemKey, LibraryItem>,
}

impl LibraryEnrichmentHost {
    /// Start with production artwork adapters. The provider adapter owns its
    /// credentials; presence is a key-*presence* view, never a key. The cache
    /// lives beside the library database.
    pub fn start(
        db_path: impl AsRef<Path>,
        config: ProviderConfig,
        presence: Arc<dyn KeyPresenceSource>,
        search: Arc<dyn MetadataSearch>,
    ) -> Result<Self, library_db::Error> {
        Self::start_with_adapters(db_path, config, presence, HostAdapters::new(search))
    }

    /// Start with injected adapters and limits. Used by hosts that already own
    /// an artwork cache and by tests; the DB is always the real v3 schema.
    pub fn start_with_adapters(
        db_path: impl AsRef<Path>,
        config: ProviderConfig,
        presence: Arc<dyn KeyPresenceSource>,
        adapters: HostAdapters,
    ) -> Result<Self, library_db::Error> {
        let path = db_path.as_ref();
        let db = Arc::new(Mutex::new(LibraryDb::open(path)?));
        let cache_root = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join("artwork");
        let cache = ArtworkCache::new(cache_root);
        let policy = adapters
            .search
            .image_configuration()
            .and_then(|configuration| ImageUrlPolicy::from_tmdb(&configuration).ok());
        let artwork = adapters
            .artwork
            .unwrap_or_else(|| Arc::new(BridgeArtworkSink::new(cache.clone())));
        let fetcher = adapters
            .fetcher
            .unwrap_or_else(|| Arc::new(DbArtworkFetcher::new(Arc::clone(&db), cache, policy)));
        let store = Arc::new(LibraryDbEnrichmentStore::new(Arc::clone(&db)));
        let service = EnrichmentService::new_with_options(
            config,
            presence,
            adapters.search,
            store,
            artwork,
            adapters.enrichment,
        );
        let prefetch = ArtworkPrefetcher::with_options(fetcher, adapters.prefetch);
        Ok(Self {
            db,
            service,
            prefetch,
            items: BTreeMap::new(),
        })
    }

    /// Queue one library item. Re-queueing an in-flight item coalesces.
    pub fn enqueue_item(&mut self, item: LibraryItem) -> Result<EnqueueResult, EnqueueError> {
        let key = ItemKey::new(item.path.clone());
        if self.items.len() >= MAX_REMEMBERED_ITEMS {
            let _ = self.items.pop_first();
        }
        self.items.insert(key, item.clone());
        self.service.enqueue(item)
    }

    /// Feed a library worker event. Only item/snapshot events carry work;
    /// scan progress and failures stay with the library UI.
    pub fn on_library_event(&mut self, event: LibraryEvent) {
        match event {
            LibraryEvent::ItemIndexed { entry } => {
                let _ = self.enqueue_item(entry.item);
            }
            LibraryEvent::ItemEnriched { item, .. } => {
                let _ = self.enqueue_item(*item);
            }
            LibraryEvent::Snapshot(entries) => {
                for entry in entries {
                    let _ = self.enqueue_item(entry.item);
                }
            }
            _ => {}
        }
    }

    /// Drain all pending enrichment notices, pump the artwork queue, and return
    /// both in host order. Call from the UI/event loop, not from a worker.
    pub fn poll(&mut self) -> Vec<HostEvent> {
        let mut events = Vec::new();
        while let Ok(event) = self.service.try_recv() {
            events.push(HostEvent::Enrichment(event));
        }
        self.prefetch.pump(Instant::now());
        events.extend(
            self.prefetch
                .drain_events()
                .into_iter()
                .map(HostEvent::Artwork),
        );
        events
    }

    /// Save a user's manual match in the DB. Returns false when the item is no
    /// longer indexed. A cached item is re-checked so the new match takes over
    /// immediately; the service never writes the override back.
    pub fn save_manual_match(
        &mut self,
        key: &ItemKey,
        value: &ManualMatch,
    ) -> Result<bool, library_db::Error> {
        let saved = {
            let db = self.db.lock().unwrap_or_else(|e| e.into_inner());
            let Some(item_id) = db.item_id_for_path(&key.as_path().to_string_lossy())? else {
                return Ok(false);
            };
            db.save_manual_match(item_id, value)?;
            true
        };
        self.refresh(key);
        Ok(saved)
    }

    /// Remove the item's manual match. Returns false when there was none.
    pub fn clear_manual_match(&mut self, key: &ItemKey) -> Result<bool, library_db::Error> {
        let cleared = {
            let db = self.db.lock().unwrap_or_else(|e| e.into_inner());
            let Some(item_id) = db.item_id_for_path(&key.as_path().to_string_lossy())? else {
                return Ok(false);
            };
            db.clear_manual_match(item_id)?
        };
        self.refresh(key);
        Ok(cleared)
    }

    /// The row the UI should show: the manual choice when present, otherwise
    /// the most recent active provider snapshot.
    pub fn active_provider_metadata(
        &self,
        key: &ItemKey,
    ) -> Result<Option<ProviderMetadata>, library_db::Error> {
        let db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        let Some(item_id) = db.item_id_for_path(&key.as_path().to_string_lossy())? else {
            return Ok(None);
        };
        db.active_provider_metadata(item_id)
    }

    /// Add visible rows at viewport priority. Keys are the exact paths stored
    /// in the library DB (as carried by library worker events).
    pub fn request_viewport<I>(&mut self, keys: I) -> usize
    where
        I: IntoIterator<Item = (String, ArtworkRole)>,
    {
        self.prefetch
            .request_batch(keys, PrefetchPriority::Viewport)
    }

    /// View-change boundary: invalidate pending/in-flight artwork and submit
    /// the new visible set. Late results from the previous view are discarded.
    pub fn set_viewport<I>(&mut self, keys: I) -> usize
    where
        I: IntoIterator<Item = (String, ArtworkRole)>,
    {
        self.prefetch.clear();
        self.request_viewport(keys)
    }

    /// Stop accepting enrichment work and invalidate artwork generations.
    /// Idempotent; the fetch worker pool is released when the host is dropped.
    pub fn shutdown(&mut self) {
        self.service.shutdown();
        self.prefetch.clear();
    }

    fn refresh(&mut self, key: &ItemKey) {
        if let Some(item) = self.items.get(key).cloned() {
            // Invalidate any in-flight generation so a stale result cannot
            // overwrite the newly chosen match.
            self.service.cancel(key);
            let _ = self.service.enqueue(item);
        }
    }
}

impl Drop for LibraryEnrichmentHost {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicU64;
    use std::sync::{Condvar, Mutex as StdMutex};
    use std::thread;
    use std::time::Duration;

    use crate::enrichment_service::ProviderFailure;
    use crate::library::{LocalMetadata, MediaKind, SidecarContext};
    use crate::library_db::{ItemInput, SourceInput};
    use crate::library_worker::{Event as LibraryWorkerEvent, LibraryEntry};
    use crate::metadata::tmdb::ImageConfiguration;
    use crate::metadata::{
        ExternalId, MediaKind as ProviderKind, MetadataQuery, ProviderId,
        ProviderMetadata as SearchMetadata,
    };
    use crate::provider_config::{KeyPresence, KeyPresenceSource, Provider as ConfigProvider};

    const MOVIE: &str = "C:/media/matrix.mkv";
    const OTHER: &str = "C:/media/other.mkv";

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct TempDb {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TempDb {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "nova-enrich-host-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self {
                path: dir.join("library.sqlite3"),
                dir,
            }
        }

        fn open(&self) -> LibraryDb {
            LibraryDb::open(&self.path).unwrap()
        }

        fn seed(&self, paths: &[&str]) {
            let db = self.open();
            let source = db
                .upsert_source(SourceInput {
                    path: "C:/media".into(),
                    name: None,
                    enabled: true,
                })
                .unwrap();
            for path in paths {
                db.upsert_item(ItemInput {
                    source_id: source.id,
                    path: (*path).into(),
                    kind: "movie".into(),
                    title: None,
                })
                .unwrap();
            }
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    struct Presence {
        configured: bool,
    }

    impl KeyPresenceSource for Presence {
        fn presence(&self, target: &str) -> KeyPresence {
            if target == ConfigProvider::Tmdb.credential_target_name() && self.configured {
                KeyPresence::Configured
            } else {
                KeyPresence::Missing
            }
        }
    }

    fn config() -> ProviderConfig {
        let mut config = ProviderConfig::default();
        config.tmdb.enabled = true;
        config
    }

    fn adapters(
        search: Arc<dyn MetadataSearch>,
        artwork: Arc<dyn ArtworkSink>,
        fetcher: Arc<dyn PrefetchFetcher>,
    ) -> HostAdapters {
        HostAdapters {
            search,
            artwork: Some(artwork),
            fetcher: Some(fetcher),
            enrichment: EnrichmentOptions {
                min_interval: Some(Duration::ZERO),
                backoff_cap: Duration::from_millis(2),
                ..EnrichmentOptions::default()
            },
            prefetch: PrefetchOptions {
                min_interval: Duration::ZERO,
                ..PrefetchOptions::default()
            },
        }
    }

    fn item(path: &str) -> LibraryItem {
        LibraryItem {
            path: PathBuf::from(path),
            kind: MediaKind::Movie,
            metadata: LocalMetadata {
                title: Some("The Matrix".into()),
                year: Some(1999),
                ..LocalMetadata::default()
            },
            metadata_issue: None,
            sidecars: SidecarContext::default(),
        }
    }

    fn entry(path: &str) -> LibraryEntry {
        LibraryEntry {
            item: item(path),
            watched: false,
            last_played_at: None,
            poster: None,
        }
    }

    fn search_metadata(id: &str, title: &str) -> SearchMetadata {
        SearchMetadata {
            external_id: ExternalId::new(ProviderId::Tmdb, ProviderKind::Movie, id),
            title: Some(title.into()),
            original_title: Some(title.into()),
            year: Some(1999),
            overview: Some("provider overview".into()),
            genres: vec!["Action".into()],
            poster_path: Some("/poster.jpg".into()),
            backdrop_path: Some("/backdrop.jpg".into()),
        }
    }

    struct Gate {
        ready: StdMutex<bool>,
        wake: Condvar,
    }

    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                ready: StdMutex::new(false),
                wake: Condvar::new(),
            })
        }

        fn wait(&self) {
            let mut ready = self.ready.lock().unwrap();
            while !*ready {
                ready = self.wake.wait(ready).unwrap();
            }
        }

        fn open(&self) {
            *self.ready.lock().unwrap() = true;
            self.wake.notify_all();
        }
    }

    #[derive(Clone)]
    struct FakeSearch {
        calls: Arc<StdMutex<Vec<String>>>,
        gate: Option<Arc<Gate>>,
        image_configuration: Option<ImageConfiguration>,
    }

    impl FakeSearch {
        fn new() -> Self {
            Self {
                calls: Arc::new(StdMutex::new(Vec::new())),
                gate: None,
                image_configuration: None,
            }
        }

        fn with_configuration(mut self) -> Self {
            self.image_configuration = Some(ImageConfiguration {
                base_url: "http://image.tmdb.org/t/p/".into(),
                secure_base_url: "https://image.tmdb.org/t/p/".into(),
                poster_sizes: vec!["w342".into()],
                backdrop_sizes: vec!["w780".into()],
            });
            self
        }

        fn with_gate(mut self, gate: Arc<Gate>) -> Self {
            self.gate = Some(gate);
            self
        }
    }

    impl MetadataSearch for FakeSearch {
        fn provider(&self) -> ConfigProvider {
            ConfigProvider::Tmdb
        }

        fn search(&self, query: &MetadataQuery) -> Result<Vec<SearchMetadata>, ProviderFailure> {
            self.calls.lock().unwrap().push(format!(
                "search:{}",
                query.title.clone().unwrap_or_default()
            ));
            if let Some(gate) = &self.gate {
                gate.wait();
            }
            Ok(vec![search_metadata("603", "The Matrix")])
        }

        fn details(&self, id: &ExternalId) -> Result<SearchMetadata, ProviderFailure> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("details:{}", id.value));
            Ok(search_metadata(&id.value, "The Matrix"))
        }

        fn image_configuration(&self) -> Option<ImageConfiguration> {
            self.image_configuration.clone()
        }
    }

    struct FakeSink {
        path: PathBuf,
    }

    impl ArtworkSink for FakeSink {
        fn fetch(
            &self,
            _item: &LibraryItem,
            _provider: &SearchMetadata,
            _policy: Option<&ImageUrlPolicy>,
            _role: ArtworkRole,
        ) -> Result<Option<PathBuf>, crate::enrichment_service::ArtworkFailure> {
            Ok(Some(self.path.clone()))
        }
    }

    #[derive(Clone)]
    struct FakeFetcher {
        paths: Arc<StdMutex<BTreeMap<String, PathBuf>>>,
        calls: Arc<StdMutex<Vec<String>>>,
        gate: Option<Arc<Gate>>,
    }

    impl FakeFetcher {
        fn new() -> Self {
            Self {
                paths: Arc::new(StdMutex::new(BTreeMap::new())),
                calls: Arc::new(StdMutex::new(Vec::new())),
                gate: None,
            }
        }

        fn with(mut self, key: &str, path: &str, gate: Option<Arc<Gate>>) -> Self {
            self.paths
                .lock()
                .unwrap()
                .insert(key.to_owned(), PathBuf::from(path));
            self.gate = gate;
            self
        }
    }

    impl PrefetchFetcher for FakeFetcher {
        fn cached(&self, _key: &crate::artwork_prefetch::PrefetchKey) -> Option<PathBuf> {
            None
        }

        fn fetch(
            &self,
            key: &crate::artwork_prefetch::PrefetchKey,
            cancel: &AtomicBool,
        ) -> Result<PathBuf, ArtworkFetchErrorKind> {
            let label = format!("{}:{}", key.item_key, key.role);
            self.calls.lock().unwrap().push(label);
            if let Some(gate) = &self.gate {
                gate.wait();
            }
            if cancel.load(Ordering::Acquire) {
                return Err(ArtworkFetchErrorKind::Cancelled);
            }
            self.paths
                .lock()
                .unwrap()
                .get(&key.item_key)
                .cloned()
                .ok_or(ArtworkFetchErrorKind::InvalidUrl)
        }
    }

    fn host_with(
        temp: &TempDb,
        search: Arc<dyn MetadataSearch>,
        artwork: Arc<dyn ArtworkSink>,
        fetcher: Arc<dyn PrefetchFetcher>,
    ) -> LibraryEnrichmentHost {
        LibraryEnrichmentHost::start_with_adapters(
            &temp.path,
            config(),
            Arc::new(Presence { configured: true }),
            adapters(search, artwork, fetcher),
        )
        .unwrap()
    }

    fn drain_until<F>(host: &mut LibraryEnrichmentHost, done: F) -> Vec<HostEvent>
    where
        F: Fn(&[HostEvent]) -> bool,
    {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut events = Vec::new();
        while Instant::now() < deadline {
            events.extend(host.poll());
            if done(&events) {
                return events;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for host events: {events:?}");
    }

    fn enrichments(events: &[HostEvent]) -> Vec<&EnrichmentEvent> {
        events
            .iter()
            .filter_map(|event| match event {
                HostEvent::Enrichment(event) => Some(event),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn library_event_enqueues_and_coalesces() {
        let temp = TempDb::new("coalesce");
        temp.seed(&[MOVIE]);
        let gate = Gate::new();
        let search = FakeSearch::new().with_gate(Arc::clone(&gate));
        let calls = Arc::clone(&search.calls);
        let mut host = host_with(
            &temp,
            Arc::new(search),
            Arc::new(FakeSink {
                path: PathBuf::from("C:/cache/poster.png"),
            }),
            Arc::new(FakeFetcher::new()),
        );

        host.on_library_event(LibraryWorkerEvent::ItemIndexed {
            entry: Box::new(entry(MOVIE)),
        });
        let events = drain_until(&mut host, |events| {
            enrichments(events)
                .iter()
                .any(|event| matches!(event, EnrichmentEvent::Progress { key, .. } if key.as_path() == Path::new(MOVIE)))
        });
        assert!(!events.is_empty());
        let first = host.enqueue_item(item(MOVIE)).unwrap();
        assert_eq!(first, EnqueueResult::Coalesced);
        gate.open();
        drain_until(&mut host, |events| {
            enrichments(events)
                .iter()
                .any(|event| matches!(event, EnrichmentEvent::Enriched { .. }))
        });
        assert_eq!(
            calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| call.starts_with("search:"))
                .count(),
            1
        );
    }

    #[test]
    fn enriched_metadata_is_persisted() {
        let temp = TempDb::new("persist");
        temp.seed(&[MOVIE]);
        let mut host = host_with(
            &temp,
            Arc::new(FakeSearch::new()),
            Arc::new(FakeSink {
                path: PathBuf::from("C:/cache/poster.png"),
            }),
            Arc::new(FakeFetcher::new()),
        );
        let key = ItemKey::new(MOVIE);
        host.enqueue_item(item(MOVIE)).unwrap();
        drain_until(&mut host, |events| {
            enrichments(events)
                .iter()
                .any(|event| matches!(event, EnrichmentEvent::Enriched { .. }))
        });

        let row = host.active_provider_metadata(&key).unwrap().unwrap();
        assert_eq!(row.provider, "tmdb");
        assert_eq!(row.provider_id, "603");
        assert_eq!(row.title.as_deref(), Some("The Matrix"));
        assert_eq!(row.revision, 1);
    }

    #[test]
    fn local_only_when_key_is_missing() {
        let temp = TempDb::new("local");
        temp.seed(&[MOVIE]);
        let search = FakeSearch::new();
        let calls = Arc::clone(&search.calls);
        let mut host = LibraryEnrichmentHost::start_with_adapters(
            &temp.path,
            config(),
            Arc::new(Presence { configured: false }),
            adapters(
                Arc::new(search),
                Arc::new(FakeSink {
                    path: PathBuf::from("C:/cache/poster.png"),
                }),
                Arc::new(FakeFetcher::new()),
            ),
        )
        .unwrap();
        host.enqueue_item(item(MOVIE)).unwrap();
        let events = drain_until(&mut host, |events| {
            enrichments(events)
                .iter()
                .any(|event| matches!(event, EnrichmentEvent::Enriched { .. }))
        });
        assert!(enrichments(&events)
            .iter()
            .any(|event| matches!(event, EnrichmentEvent::Enriched { metadata: None, .. })));
        assert!(calls.lock().unwrap().is_empty());
        assert!(host
            .active_provider_metadata(&ItemKey::new(MOVIE))
            .unwrap()
            .is_none());
    }

    #[test]
    fn manual_match_wins_over_search_and_clear_restores_it() {
        let temp = TempDb::new("manual");
        temp.seed(&[MOVIE]);
        let search = FakeSearch::new();
        let calls = Arc::clone(&search.calls);
        let mut host = host_with(
            &temp,
            Arc::new(search),
            Arc::new(FakeSink {
                path: PathBuf::from("C:/cache/poster.png"),
            }),
            Arc::new(FakeFetcher::new()),
        );
        let key = ItemKey::new(MOVIE);
        assert!(host
            .save_manual_match(
                &key,
                &ManualMatch {
                    kind: "movie".into(),
                    provider: "tmdb".into(),
                    provider_id: "777".into(),
                    confidence: 100,
                    revision: 1,
                }
            )
            .unwrap());
        host.enqueue_item(item(MOVIE)).unwrap();
        drain_until(&mut host, |events| {
            enrichments(events)
                .iter()
                .any(|event| matches!(event, EnrichmentEvent::Enriched { .. }))
        });
        assert!(calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call == "details:777"));
        assert!(!calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("search:")));
        assert_eq!(
            host.active_provider_metadata(&key)
                .unwrap()
                .unwrap()
                .provider_id,
            "777"
        );

        assert!(host.clear_manual_match(&key).unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("search:"))
            && Instant::now() < deadline
        {
            let _ = host.poll();
            thread::sleep(Duration::from_millis(5));
        }
        drain_until(&mut host, |events| {
            enrichments(events)
                .iter()
                .any(|event| matches!(event, EnrichmentEvent::Enriched { .. }))
        });
        assert!(calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("search:")));
        assert!(temp.open().load_manual_match(1).unwrap().is_none());
    }

    #[test]
    fn artwork_ready_event_is_reported() {
        let temp = TempDb::new("artwork-ready");
        temp.seed(&[MOVIE]);
        let sink_path = PathBuf::from("C:/cache/matrix-poster.png");
        let mut host = host_with(
            &temp,
            Arc::new(FakeSearch::new()),
            Arc::new(FakeSink {
                path: sink_path.clone(),
            }),
            Arc::new(FakeFetcher::new()),
        );
        host.enqueue_item(item(MOVIE)).unwrap();
        let events = drain_until(&mut host, |events| {
            enrichments(events).iter().any(|event| {
                matches!(
                    event,
                    EnrichmentEvent::ArtworkReady {
                        role: ArtworkRole::Poster,
                        ..
                    }
                )
            })
        });
        assert!(enrichments(&events).iter().any(|event| matches!(
            event,
            EnrichmentEvent::ArtworkReady { key, role: ArtworkRole::Poster, path }
                if key.as_path() == Path::new(MOVIE) && path == &sink_path
        )));
    }

    fn seed_row(temp: &TempDb, path: &str, poster: &str, backdrop: &str) {
        let db = temp.open();
        let item_id = db.item_id_for_path(path).unwrap().unwrap();
        db.save_provider_metadata(
            item_id,
            &ProviderMetadata {
                kind: "movie".into(),
                provider: "tmdb".into(),
                provider_id: "603".into(),
                title: None,
                year: Some(1999),
                overview: None,
                rating: None,
                runtime_seconds: None,
                genres: Vec::new(),
                poster_path: Some(poster.into()),
                backdrop_path: Some(backdrop.into()),
                fetched_at: 1_700_000_000,
                revision: 1,
            },
        )
        .unwrap();
    }

    #[test]
    fn viewport_requests_prefetch_visible_artwork() {
        let temp = TempDb::new("viewport");
        temp.seed(&[MOVIE, OTHER]);
        seed_row(&temp, MOVIE, "/poster.jpg", "/backdrop.jpg");
        seed_row(&temp, OTHER, "/poster2.jpg", "/backdrop2.jpg");
        let fetcher = FakeFetcher::new()
            .with(MOVIE, "C:/cache/movie.png", None)
            .with(OTHER, "C:/cache/other.png", None);
        let calls = Arc::clone(&fetcher.calls);
        let mut host = host_with(
            &temp,
            Arc::new(FakeSearch::new().with_configuration()),
            Arc::new(FakeSink {
                path: PathBuf::from("C:/cache/poster.png"),
            }),
            Arc::new(fetcher),
        );

        let queued = host.request_viewport([
            (MOVIE.to_owned(), ArtworkRole::Poster),
            (MOVIE.to_owned(), ArtworkRole::Fanart),
            (OTHER.to_owned(), ArtworkRole::Poster),
        ]);
        assert_eq!(queued, 3);
        let events = drain_until(&mut host, |events| {
            events
                .iter()
                .filter(|event| {
                    matches!(
                        event,
                        HostEvent::Artwork(ArtworkPrefetchEvent::Ready { .. })
                    )
                })
                .count()
                >= 3
        });
        let ready: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                HostEvent::Artwork(ArtworkPrefetchEvent::Ready { key, .. }) => Some(key.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(ready.len(), 3);
        assert!(calls.lock().unwrap().contains(&format!("{MOVIE}:poster")));
        assert!(calls.lock().unwrap().contains(&format!("{MOVIE}:fanart")));
        assert!(events.iter().any(|event| matches!(
            event,
            HostEvent::Artwork(ArtworkPrefetchEvent::Requested {
                priority: PrefetchPriority::Viewport,
                ..
            })
        )));
    }

    #[test]
    fn viewport_change_invalidates_stale_fetch() {
        let temp = TempDb::new("stale");
        temp.seed(&[MOVIE, OTHER]);
        let gate = Gate::new();
        let fetcher = FakeFetcher::new()
            .with(MOVIE, "C:/cache/movie.png", Some(Arc::clone(&gate)))
            .with(OTHER, "C:/cache/other.png", None);
        let mut host = host_with(
            &temp,
            Arc::new(FakeSearch::new()),
            Arc::new(FakeSink {
                path: PathBuf::from("C:/cache/poster.png"),
            }),
            Arc::new(fetcher),
        );
        host.request_viewport([(MOVIE.to_owned(), ArtworkRole::Poster)]);
        let requested = drain_until(&mut host, |events| {
            events.iter().any(|event| {
                matches!(
                    event,
                    HostEvent::Artwork(ArtworkPrefetchEvent::Requested { .. })
                )
            })
        });
        let old_generation = requested
            .iter()
            .find_map(|event| match event {
                HostEvent::Artwork(ArtworkPrefetchEvent::Requested { generation, .. }) => {
                    Some(*generation)
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            host.set_viewport([(OTHER.to_owned(), ArtworkRole::Poster)]),
            1
        );
        gate.open();
        let events = drain_until(&mut host, |events| {
            events.iter().any(|event| {
                matches!(
                    event,
                    HostEvent::Artwork(ArtworkPrefetchEvent::Ready { .. })
                )
            })
        });
        assert!(events.iter().all(|event| match event {
            HostEvent::Artwork(ArtworkPrefetchEvent::Ready { generation, .. }) =>
                *generation != old_generation,
            _ => true,
        }));
    }

    #[test]
    fn shutdown_stops_accepting_enrichment() {
        let temp = TempDb::new("shutdown");
        temp.seed(&[MOVIE]);
        let mut host = host_with(
            &temp,
            Arc::new(FakeSearch::new()),
            Arc::new(FakeSink {
                path: PathBuf::from("C:/cache/poster.png"),
            }),
            Arc::new(FakeFetcher::new()),
        );
        host.enqueue_item(item(MOVIE)).unwrap();
        drain_until(&mut host, |events| {
            enrichments(events)
                .iter()
                .any(|event| matches!(event, EnrichmentEvent::Enriched { .. }))
        });
        host.shutdown();
        assert_eq!(host.enqueue_item(item(MOVIE)), Err(EnqueueError::Shutdown));
        host.shutdown();
    }

    #[test]
    fn start_builds_real_db_and_artwork_adapters() {
        let temp = TempDb::new("start");
        temp.seed(&[MOVIE]);
        let mut host = LibraryEnrichmentHost::start(
            &temp.path,
            config(),
            Arc::new(Presence { configured: true }),
            Arc::new(FakeSearch::new().with_configuration()),
        )
        .unwrap();
        assert!(host
            .active_provider_metadata(&ItemKey::new(MOVIE))
            .unwrap()
            .is_none());
        host.request_viewport([(MOVIE.to_owned(), ArtworkRole::Poster)]);
        // No provider row yet, so the real fetcher rejects instead of hitting
        // the network; the host stays quiet and shuts down cleanly.
        let _ = host.poll();
        host.shutdown();
    }
}

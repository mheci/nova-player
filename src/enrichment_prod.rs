//! Production adapters for [`crate::enrichment_service`].
//!
//! The service itself only knows presence, fixed failures and provider-relative
//! artwork paths. This module supplies the real edges: a TMDB v3 search client,
//! a SQLite-backed store, and a credential-store presence view. No adapter logs
//! a key, a request URL or a stored secret, and none of them requires GPUI.

use std::sync::{Arc, Mutex, MutexGuard};

use crate::artwork::ArtworkCache;
use crate::credentials::{CredentialError, CredentialStore};
use crate::enrichment_service::{
    ArtworkSink, BridgeArtworkSink, EnrichmentOptions, EnrichmentService, EnrichmentStore, ItemKey,
    ManualSnapshot, MetadataSearch, ProviderFailure, ProviderSnapshot, StoreError,
};
use crate::library_db::LibraryDb;
use crate::metadata::http::{TmdbClient, TmdbError};
use crate::metadata::tmdb::{
    ImageConfiguration, MovieDetails, MovieSearchResponse, TvDetails, TvSearchResponse,
};
use crate::metadata::{
    ExternalId, MediaKind as ProviderKind, MetadataQuery, ProviderId, ProviderMetadata,
};
use crate::provider_config::{
    presence_from_validation, validate_key, KeyPresence, KeyPresenceSource, Provider,
};

// ---------------------------------------------------------------------------
// TMDB search adapter
// ---------------------------------------------------------------------------

/// The narrow slice of `TmdbClient` the adapter needs. Keeping it behind a
/// private trait lets tests exercise the mapping without any network traffic.
trait TmdbTransport: Send + Sync {
    fn search_movie(
        &self,
        title: &str,
        year: Option<i32>,
        page: u32,
    ) -> Result<MovieSearchResponse, TmdbError>;
    fn search_tv(
        &self,
        title: &str,
        year: Option<i32>,
        page: u32,
    ) -> Result<TvSearchResponse, TmdbError>;
    fn movie_details(&self, id: u64) -> Result<MovieDetails, TmdbError>;
    fn tv_details(&self, id: u64) -> Result<TvDetails, TmdbError>;
}

impl TmdbTransport for TmdbClient {
    fn search_movie(
        &self,
        title: &str,
        year: Option<i32>,
        page: u32,
    ) -> Result<MovieSearchResponse, TmdbError> {
        TmdbClient::search_movie(self, title, year, page)
    }

    fn search_tv(
        &self,
        title: &str,
        year: Option<i32>,
        page: u32,
    ) -> Result<TvSearchResponse, TmdbError> {
        TmdbClient::search_tv(self, title, year, page)
    }

    fn movie_details(&self, id: u64) -> Result<MovieDetails, TmdbError> {
        TmdbClient::movie_details(self, id)
    }

    fn tv_details(&self, id: u64) -> Result<TvDetails, TmdbError> {
        TmdbClient::tv_details(self, id)
    }
}

/// `MetadataSearch` over a blocking TMDB v3 client. The client owns the key and
/// its configured language; `include_adult` is always false at the transport.
/// Artwork paths stay provider-relative for `artwork_bridge` to resolve.
pub struct TmdbSearch {
    transport: Box<dyn TmdbTransport>,
    image_configuration: Option<ImageConfiguration>,
}

impl TmdbSearch {
    /// Build the client in the credential layer; this module never reads a key.
    /// `image_configuration` is supplied when TMDB configuration is available.
    pub fn new(client: TmdbClient, image_configuration: Option<ImageConfiguration>) -> Self {
        Self {
            transport: Box::new(client),
            image_configuration,
        }
    }

    #[cfg(test)]
    fn with_transport(
        transport: Box<dyn TmdbTransport>,
        image_configuration: Option<ImageConfiguration>,
    ) -> Self {
        Self {
            transport,
            image_configuration,
        }
    }
}

impl MetadataSearch for TmdbSearch {
    fn provider(&self) -> Provider {
        Provider::Tmdb
    }

    fn search(&self, query: &MetadataQuery) -> Result<Vec<ProviderMetadata>, ProviderFailure> {
        let Some(title) = query
            .title
            .as_deref()
            .filter(|title| !title.trim().is_empty())
        else {
            // No title to look up; the service offers an empty candidate set
            // (and any user-selected manual match still takes over).
            return Ok(Vec::new());
        };
        let results = match query.kind {
            ProviderKind::Movie => self
                .transport
                .search_movie(title, query.year, 1)
                .map(|page| {
                    page.results
                        .into_iter()
                        .map(ProviderMetadata::from)
                        .collect()
                }),
            ProviderKind::Tv => self.transport.search_tv(title, query.year, 1).map(|page| {
                page.results
                    .into_iter()
                    .map(ProviderMetadata::from)
                    .collect()
            }),
        };
        results.map_err(map_tmdb_error)
    }

    fn details(&self, id: &ExternalId) -> Result<ProviderMetadata, ProviderFailure> {
        if id.provider != ProviderId::Tmdb {
            return Err(ProviderFailure::Invalid);
        }
        let numeric: u64 = id
            .value
            .trim()
            .parse()
            .map_err(|_| ProviderFailure::Invalid)?;
        if numeric == 0 {
            return Err(ProviderFailure::Invalid);
        }
        match id.kind {
            ProviderKind::Movie => self
                .transport
                .movie_details(numeric)
                .map(ProviderMetadata::from),
            ProviderKind::Tv => self
                .transport
                .tv_details(numeric)
                .map(ProviderMetadata::from),
        }
        .map_err(map_tmdb_error)
    }

    fn image_configuration(&self) -> Option<ImageConfiguration> {
        self.image_configuration.clone()
    }
}

fn map_tmdb_error(error: TmdbError) -> ProviderFailure {
    match error {
        TmdbError::Unauthorized => ProviderFailure::Auth,
        TmdbError::NotFound => ProviderFailure::NotFound,
        TmdbError::RateLimited { retry_after } => ProviderFailure::RateLimited {
            retry_after_ms: retry_after
                .map(|delay| u64::try_from(delay.as_millis()).unwrap_or(u64::MAX)),
        },
        TmdbError::Timeout
        | TmdbError::Server { .. }
        | TmdbError::RedirectBlocked
        | TmdbError::UnexpectedStatus { .. }
        | TmdbError::Transport => ProviderFailure::Transient,
        TmdbError::InvalidApiKey
        | TmdbError::InvalidLanguage
        | TmdbError::InvalidTitle
        | TmdbError::InvalidPage
        | TmdbError::InvalidId
        | TmdbError::UrlTooLong { .. }
        | TmdbError::BodyTooLarge { .. }
        | TmdbError::InvalidJson => ProviderFailure::Invalid,
    }
}

// ---------------------------------------------------------------------------
// SQLite enrichment store adapter
// ---------------------------------------------------------------------------

/// `EnrichmentStore` backed by the v3 `library_db` schema. The connection is
/// mutex-guarded because `rusqlite::Connection` is `Send` but not `Sync`.
pub struct LibraryDbEnrichmentStore {
    db: Arc<Mutex<LibraryDb>>,
}

impl LibraryDbEnrichmentStore {
    pub fn new(db: Arc<Mutex<LibraryDb>>) -> Self {
        Self { db }
    }

    fn lock(&self) -> MutexGuard<'_, LibraryDb> {
        self.db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn item_id(&self, key: &ItemKey) -> Option<i64> {
        let path = key.as_path().to_string_lossy();
        self.lock().item_id_for_path(&path).ok().flatten()
    }
}

impl EnrichmentStore for LibraryDbEnrichmentStore {
    fn load_manual_match(&self, key: &ItemKey) -> Option<ManualSnapshot> {
        let item_id = self.item_id(key)?;
        let matched = self.lock().load_manual_match(item_id).ok().flatten()?;
        Some(ManualSnapshot {
            provider: provider_from_str(&matched.provider)?,
            provider_id: matched.provider_id,
            kind: manual_kind(&matched.kind),
            confidence: matched.confidence,
        })
    }

    fn save_provider_metadata(
        &self,
        key: &ItemKey,
        value: &ProviderSnapshot,
    ) -> Result<(), StoreError> {
        let item_id = self.item_id(key).ok_or(StoreError::Unavailable)?;
        let mut row = snapshot_to_row(value)?;
        let db = self.lock();

        // Revisions move forward per (item, provider, provider_id); a repeated
        // snapshot from the service must not silently roll one back.
        if let Ok(Some(active)) =
            db.load_provider_metadata(item_id, &row.provider, &row.provider_id)
        {
            if row.revision <= active.revision {
                row.revision = active.revision.saturating_add(1);
            }
        }
        db.save_provider_metadata(item_id, &row)
            .map_err(|_| StoreError::Rejected)
    }
}

/// Map a service snapshot to the bounded DB row. The DB re-validates every
/// field; here we only normalize the kind so provider `Tv` rows land in the
/// `series` set the schema accepts.
fn snapshot_to_row(
    value: &ProviderSnapshot,
) -> Result<crate::library_db::ProviderMetadata, StoreError> {
    let kind = db_kind(&value.kind).ok_or(StoreError::Rejected)?;
    Ok(crate::library_db::ProviderMetadata {
        kind,
        provider: value.provider.clone(),
        provider_id: value.provider_id.clone(),
        title: value.title.clone(),
        year: value.year,
        overview: value.overview.clone(),
        rating: value.rating,
        runtime_seconds: value.runtime_seconds,
        genres: value.genres.clone(),
        poster_path: value.poster_path.clone(),
        backdrop_path: value.backdrop_path.clone(),
        fetched_at: value.fetched_at,
        revision: value.revision,
    })
}

fn db_kind(kind: &str) -> Option<String> {
    match kind.trim() {
        "tv" | "Tv" | "TV" => Some("series".to_owned()),
        "movie" | "series" | "season" | "episode" | "other" => Some(kind.trim().to_owned()),
        _ => None,
    }
}

fn manual_kind(kind: &str) -> ProviderKind {
    match kind.trim() {
        "series" | "tv" | "Tv" | "TV" => ProviderKind::Tv,
        _ => ProviderKind::Movie,
    }
}

fn provider_from_str(value: &str) -> Option<Provider> {
    match value.trim().to_ascii_lowercase().as_str() {
        "tmdb" => Some(Provider::Tmdb),
        "tvdb" => Some(Provider::Tvdb),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Credential presence adapter
// ---------------------------------------------------------------------------

/// Presence-only view over a secret store. Implementations return the secret
/// only long enough to shape-check it; nothing here persists or reports it.
pub trait KeyLookup: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<String>, CredentialError>;
}

impl KeyLookup for CredentialStore {
    fn get(&self, key: &str) -> Result<Option<String>, CredentialError> {
        CredentialStore::get(self, key)
    }
}

/// Adapts `CredentialStore` to [`KeyPresenceSource`]. The full credential
/// target selects the provider so `validate_key` uses the right bounds.
pub struct CredentialPresence {
    lookup: Box<dyn KeyLookup>,
}

impl Default for CredentialPresence {
    fn default() -> Self {
        Self::new(CredentialStore)
    }
}

impl CredentialPresence {
    pub fn new(lookup: impl KeyLookup + 'static) -> Self {
        Self {
            lookup: Box::new(lookup),
        }
    }
}

impl KeyPresenceSource for CredentialPresence {
    fn presence(&self, target: &str) -> KeyPresence {
        let Some(provider) = Provider::ALL
            .iter()
            .copied()
            .find(|provider| provider.credential_target_name() == target)
        else {
            return KeyPresence::Missing;
        };
        match self.lookup.get(provider.credential_target()) {
            Ok(Some(secret)) => {
                let presence = presence_from_validation(validate_key(provider, &secret));
                drop(secret);
                presence
            }
            Ok(None) | Err(_) => KeyPresence::Missing,
        }
    }
}

// ---------------------------------------------------------------------------
// Wiring
// ---------------------------------------------------------------------------

/// Build the production service. The caller owns key material and supplies a
/// configured `TmdbClient`, the shared library database and the artwork cache;
/// an `ImageConfiguration`, when available, enables remote artwork resolution.
pub fn build_service(
    config: crate::provider_config::ProviderConfig,
    client: TmdbClient,
    db: Arc<Mutex<LibraryDb>>,
    cache: ArtworkCache,
    image_configuration: Option<ImageConfiguration>,
    options: EnrichmentOptions,
) -> EnrichmentService {
    let presence: Arc<dyn KeyPresenceSource> = Arc::new(CredentialPresence::default());
    let search: Arc<dyn MetadataSearch> = Arc::new(TmdbSearch::new(client, image_configuration));
    let store: Arc<dyn EnrichmentStore> = Arc::new(LibraryDbEnrichmentStore::new(db));
    let artwork: Arc<dyn ArtworkSink> = Arc::new(BridgeArtworkSink::new(cache));
    EnrichmentService::new_with_options(config, presence, search, store, artwork, options)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::library_db::{ItemInput, ManualMatch, SourceInput};
    use crate::metadata::tmdb::{
        parse_configuration, parse_movie_details, parse_movie_search, parse_tv_details,
        parse_tv_search,
    };

    fn image_configuration() -> ImageConfiguration {
        parse_configuration(
            r#"{"images":{
                "base_url":"http://image.tmdb.org/t/p/",
                "secure_base_url":"https://image.tmdb.org/t/p/",
                "poster_sizes":["w342","w500","original"],
                "backdrop_sizes":["w780","original"]
            }}"#,
        )
        .unwrap()
        .images
    }

    #[derive(Clone)]
    struct FakeTransport {
        movie_page: MovieSearchResponse,
        tv_page: TvSearchResponse,
        movie: MovieDetails,
        show: TvDetails,
        failure: Option<TmdbError>,
    }

    impl FakeTransport {
        fn new() -> Self {
            Self {
                movie_page: parse_movie_search(
                    r#"{"page":1,"total_pages":1,"total_results":1,"results":[
                        {"id":603,"title":"The Matrix","release_date":"1999-03-31",
                         "poster_path":"/matrix.jpg","backdrop_path":"/matrix-backdrop.jpg"}]}"#,
                )
                .unwrap(),
                tv_page: parse_tv_search(
                    r#"{"page":1,"total_pages":1,"total_results":1,"results":[
                        {"id":1396,"name":"Breaking Bad","first_air_date":"2008-01-20",
                         "poster_path":"/breaking-bad.jpg"}]}"#,
                )
                .unwrap(),
                movie: parse_movie_details(
                    r#"{"id":603,"title":"The Matrix","release_date":"1999-03-31",
                        "genres":[{"id":28,"name":"Action"}],"poster_path":"/matrix.jpg",
                        "backdrop_path":"/matrix-backdrop.jpg"}"#,
                )
                .unwrap(),
                show: parse_tv_details(
                    r#"{"id":1396,"name":"Breaking Bad","first_air_date":"2008-01-20",
                        "genres":[{"id":18,"name":"Drama"}],"backdrop_path":"/bb-backdrop.jpg"}"#,
                )
                .unwrap(),
                failure: None,
            }
        }

        fn result<T>(&self, value: T) -> Result<T, TmdbError> {
            match &self.failure {
                Some(error) => Err(error.clone()),
                None => Ok(value),
            }
        }
    }

    impl TmdbTransport for FakeTransport {
        fn search_movie(
            &self,
            _title: &str,
            _year: Option<i32>,
            _page: u32,
        ) -> Result<MovieSearchResponse, TmdbError> {
            self.result(self.movie_page.clone())
        }

        fn search_tv(
            &self,
            _title: &str,
            _year: Option<i32>,
            _page: u32,
        ) -> Result<TvSearchResponse, TmdbError> {
            self.result(self.tv_page.clone())
        }

        fn movie_details(&self, _id: u64) -> Result<MovieDetails, TmdbError> {
            self.result(self.movie.clone())
        }

        fn tv_details(&self, _id: u64) -> Result<TvDetails, TmdbError> {
            self.result(self.show.clone())
        }
    }

    fn query(kind: ProviderKind, title: Option<&str>) -> MetadataQuery {
        MetadataQuery {
            kind,
            title: title.map(str::to_owned),
            year: Some(1999),
            external_ids: Vec::new(),
        }
    }

    #[test]
    fn tmdb_search_maps_movie_tv_details_and_relative_artwork() {
        let image = image_configuration();
        let search =
            TmdbSearch::with_transport(Box::new(FakeTransport::new()), Some(image.clone()));

        assert_eq!(search.provider(), Provider::Tmdb);
        let movies = search
            .search(&query(ProviderKind::Movie, Some("The Matrix")))
            .unwrap();
        assert_eq!(movies.len(), 1);
        assert_eq!(movies[0].external_id.provider, ProviderId::Tmdb);
        assert_eq!(movies[0].external_id.kind, ProviderKind::Movie);
        assert_eq!(movies[0].external_id.value, "603");
        assert_eq!(movies[0].poster_path.as_deref(), Some("/matrix.jpg"));

        let shows = search
            .search(&query(ProviderKind::Tv, Some("Breaking Bad")))
            .unwrap();
        assert_eq!(shows[0].external_id.kind, ProviderKind::Tv);
        assert_eq!(shows[0].year, Some(2008));

        let movie = search
            .details(&ExternalId::new(
                ProviderId::Tmdb,
                ProviderKind::Movie,
                "603",
            ))
            .unwrap();
        assert_eq!(movie.genres, ["Action"]);
        assert_eq!(movie.backdrop_path.as_deref(), Some("/matrix-backdrop.jpg"));
        let show = search
            .details(&ExternalId::new(ProviderId::Tmdb, ProviderKind::Tv, "1396"))
            .unwrap();
        assert_eq!(show.genres, ["Drama"]);
        let configured = search.image_configuration().expect("image configuration");
        assert_eq!(configured.secure_base_url, image.secure_base_url);
        assert_eq!(configured.poster_sizes, image.poster_sizes);
        assert_eq!(configured.backdrop_sizes, image.backdrop_sizes);
    }

    #[test]
    fn tmdb_search_maps_failures_and_rejects_bad_ids() {
        let mut transport = FakeTransport::new();
        let search = TmdbSearch::with_transport(Box::new(transport.clone()), None);

        transport.failure = Some(TmdbError::Unauthorized);
        let auth = TmdbSearch::with_transport(Box::new(transport.clone()), None);
        assert_eq!(
            auth.search(&query(ProviderKind::Movie, Some("The Matrix"))),
            Err(ProviderFailure::Auth)
        );
        transport.failure = Some(TmdbError::RateLimited {
            retry_after: Some(Duration::from_millis(1500)),
        });
        let limited = TmdbSearch::with_transport(Box::new(transport.clone()), None);
        assert_eq!(
            limited.search(&query(ProviderKind::Movie, Some("The Matrix"))),
            Err(ProviderFailure::RateLimited {
                retry_after_ms: Some(1500)
            })
        );
        transport.failure = Some(TmdbError::InvalidJson);
        let invalid = TmdbSearch::with_transport(Box::new(transport), None);
        assert_eq!(
            invalid.search(&query(ProviderKind::Movie, Some("The Matrix"))),
            Err(ProviderFailure::Invalid)
        );

        assert_eq!(
            search.details(&ExternalId::new(
                ProviderId::Tvdb,
                ProviderKind::Movie,
                "603"
            )),
            Err(ProviderFailure::Invalid)
        );
        assert_eq!(
            search.details(&ExternalId::new(
                ProviderId::Tmdb,
                ProviderKind::Movie,
                "nope"
            )),
            Err(ProviderFailure::Invalid)
        );
        assert_eq!(
            search.details(&ExternalId::new(ProviderId::Tmdb, ProviderKind::Movie, "0")),
            Err(ProviderFailure::Invalid)
        );
        assert!(search
            .search(&query(ProviderKind::Movie, None))
            .unwrap()
            .is_empty());
    }

    struct TempDb {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TempDb {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "nova-enrichment-prod-test-{label}-{}-{}",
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
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    const MOVIE_PATH: &str = "C:/media/matrix.mkv";
    const SHOW_PATH: &str = "C:/media/breaking-bad.mkv";

    fn seeded(
        label: &str,
    ) -> (
        TempDb,
        Arc<Mutex<LibraryDb>>,
        LibraryDbEnrichmentStore,
        i64,
        i64,
    ) {
        let temp = TempDb::new(label);
        let db = Arc::new(Mutex::new(temp.open()));
        let (movie_id, show_id) = {
            let connection = db.lock().unwrap();
            let source = connection
                .upsert_source(SourceInput {
                    path: "C:/media".into(),
                    name: None,
                    enabled: true,
                })
                .unwrap();
            let movie = connection
                .upsert_item(ItemInput {
                    source_id: source.id,
                    path: MOVIE_PATH.into(),
                    kind: "movie".into(),
                    title: None,
                })
                .unwrap();
            let show = connection
                .upsert_item(ItemInput {
                    source_id: source.id,
                    path: SHOW_PATH.into(),
                    kind: "series".into(),
                    title: None,
                })
                .unwrap();
            (movie.id, show.id)
        };
        let store = LibraryDbEnrichmentStore::new(Arc::clone(&db));
        (temp, db, store, movie_id, show_id)
    }

    fn snapshot(kind: &str, revision: i64) -> ProviderSnapshot {
        ProviderSnapshot {
            kind: kind.into(),
            provider: "tmdb".into(),
            provider_id: "603".into(),
            title: Some("The Matrix".into()),
            year: Some(1999),
            overview: Some("Provider overview".into()),
            rating: Some(8.2),
            runtime_seconds: Some(8160),
            genres: vec!["Action".into(), "Science Fiction".into()],
            poster_path: Some("/matrix.jpg".into()),
            backdrop_path: Some("/matrix-backdrop.jpg".into()),
            fetched_at: 1_700_000_000,
            revision,
        }
    }

    #[test]
    fn store_round_trips_provider_metadata() {
        let (_temp, db, store, item_id, _) = seeded("roundtrip");
        let value = snapshot("movie", 1);
        store
            .save_provider_metadata(&ItemKey::new(MOVIE_PATH), &value)
            .unwrap();

        let row = db
            .lock()
            .unwrap()
            .load_provider_metadata(item_id, "tmdb", "603")
            .unwrap()
            .unwrap();
        assert_eq!(row.kind, "movie");
        assert_eq!(row.provider, value.provider);
        assert_eq!(row.provider_id, value.provider_id);
        assert_eq!(row.title, value.title);
        assert_eq!(row.year, value.year);
        assert_eq!(row.overview, value.overview);
        assert_eq!(row.rating, value.rating);
        assert_eq!(row.runtime_seconds, value.runtime_seconds);
        assert_eq!(row.genres, value.genres);
        assert_eq!(row.poster_path, value.poster_path);
        assert_eq!(row.backdrop_path, value.backdrop_path);
        assert_eq!(row.fetched_at, value.fetched_at);
        assert_eq!(row.revision, 1);
    }

    #[test]
    fn manual_match_is_loaded_with_kind_mapping_and_never_overwritten() {
        let (_temp, db, store, item_id, _) = seeded("manual");
        let manual = ManualMatch {
            kind: "series".into(),
            provider: "tmdb".into(),
            provider_id: "603".into(),
            confidence: 90,
            revision: 1,
        };
        db.lock()
            .unwrap()
            .save_manual_match(item_id, &manual)
            .unwrap();

        let loaded = store
            .load_manual_match(&ItemKey::new(MOVIE_PATH))
            .expect("manual match must load");
        assert_eq!(loaded.provider, Provider::Tmdb);
        assert_eq!(loaded.provider_id, "603");
        assert_eq!(loaded.kind, ProviderKind::Tv);
        assert_eq!(loaded.confidence, 90);

        store
            .save_provider_metadata(&ItemKey::new(MOVIE_PATH), &snapshot("movie", 1))
            .unwrap();
        assert_eq!(
            db.lock().unwrap().load_manual_match(item_id).unwrap(),
            Some(manual)
        );
    }

    #[test]
    fn missing_item_has_no_manual_and_rejects_saves() {
        let (_temp, _db, store, _, _) = seeded("missing");
        let key = ItemKey::new("C:/media/not-indexed.mkv");
        assert!(store.load_manual_match(&key).is_none());
        assert_eq!(
            store.save_provider_metadata(&key, &snapshot("movie", 1)),
            Err(StoreError::Unavailable)
        );
    }

    #[test]
    fn repeated_saves_advance_the_revision() {
        let (_temp, db, store, item_id, _) = seeded("revision");
        let key = ItemKey::new(MOVIE_PATH);
        let revision = || {
            db.lock()
                .unwrap()
                .load_provider_metadata(item_id, "tmdb", "603")
                .unwrap()
                .unwrap()
                .revision
        };

        store
            .save_provider_metadata(&key, &snapshot("movie", 1))
            .unwrap();
        assert_eq!(revision(), 1);
        store
            .save_provider_metadata(&key, &snapshot("movie", 1))
            .unwrap();
        assert_eq!(revision(), 2);
        store
            .save_provider_metadata(&key, &snapshot("movie", 9))
            .unwrap();
        assert_eq!(revision(), 9);
        store
            .save_provider_metadata(&key, &snapshot("movie", 2))
            .unwrap();
        assert_eq!(revision(), 10);
    }

    #[test]
    fn provider_kind_maps_to_series_for_tv_rows() {
        let (_temp, db, store, _, show_id) = seeded("kind");
        store
            .save_provider_metadata(&ItemKey::new(SHOW_PATH), &snapshot("tv", 1))
            .unwrap();
        let row = db
            .lock()
            .unwrap()
            .load_provider_metadata(show_id, "tmdb", "603")
            .unwrap()
            .unwrap();
        assert_eq!(row.kind, "series");
        assert_eq!(manual_kind("series"), ProviderKind::Tv);
        assert_eq!(manual_kind("tv"), ProviderKind::Tv);
        assert_eq!(manual_kind("movie"), ProviderKind::Movie);
        assert_eq!(manual_kind("episode"), ProviderKind::Movie);
    }

    #[test]
    fn provider_snapshot_conversion_is_bounded() {
        assert_eq!(snapshot_to_row(&snapshot("Tv", 3)).unwrap().kind, "series");
        assert_eq!(
            snapshot_to_row(&snapshot("episode", 1)).unwrap().kind,
            "episode"
        );
        assert_eq!(
            snapshot_to_row(&snapshot("unknown", 1)),
            Err(StoreError::Rejected)
        );

        let (_temp, db, store, item_id, _) = seeded("rejected");
        let mut bad = snapshot("movie", 1);
        bad.rating = Some(f64::NAN);
        let row = snapshot_to_row(&bad).unwrap();
        assert!(db
            .lock()
            .unwrap()
            .save_provider_metadata(item_id, &row)
            .is_err());
        assert_eq!(
            store.save_provider_metadata(&ItemKey::new(MOVIE_PATH), &bad),
            Err(StoreError::Rejected)
        );
    }

    struct FakeLookup {
        result: Result<Option<String>, CredentialError>,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl KeyLookup for FakeLookup {
        fn get(&self, key: &str) -> Result<Option<String>, CredentialError> {
            self.seen.lock().unwrap().push(key.to_owned());
            self.result.clone()
        }
    }

    fn lookup(
        result: Result<Option<String>, CredentialError>,
    ) -> (CredentialPresence, Arc<Mutex<Vec<String>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let presence = CredentialPresence::new(FakeLookup {
            result,
            seen: Arc::clone(&seen),
        });
        (presence, seen)
    }

    #[test]
    fn credential_presence_reports_shape_only() {
        let target = Provider::Tmdb.credential_target_name();
        let valid = "A".repeat(20);

        let (configured, seen) = lookup(Ok(Some(valid.clone())));
        assert_eq!(configured.presence(&target), KeyPresence::Configured);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![Provider::Tmdb.credential_target()]
        );

        let (invalid, _) = lookup(Ok(Some("short".into())));
        assert_eq!(invalid.presence(&target), KeyPresence::InvalidFormat);
        let (missing, _) = lookup(Ok(None));
        assert_eq!(missing.presence(&target), KeyPresence::Missing);
        let (errored, _) = lookup(Err(CredentialError::AccessDenied { code: 5 }));
        assert_eq!(errored.presence(&target), KeyPresence::Missing);
        let (unknown, seen) = lookup(Ok(Some(valid)));
        assert_eq!(
            unknown.presence("nova-player/unknown"),
            KeyPresence::Missing
        );
        assert!(seen.lock().unwrap().is_empty());
    }
}

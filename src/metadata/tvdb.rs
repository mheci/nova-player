//! Blocking TVDB v4 client.
//!
//! The caller supplies both keys; they are sent only in the login body and are
//! never stored in any log, error, or `Debug` surface. Requests always target
//! the fixed v4 HTTPS origin, redirects are not followed, responses are capped,
//! and an expired or rejected bearer token is refreshed once before failing.
//!
//! HTTP is abstracted by [`TvdbTransport`] so tests can drive the full client
//! (login, refresh, search, details, rate limits) without a network. Production
//! uses ureq through [`UreqTransport`].

use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use ureq::http::HeaderMap;

use super::{ExternalId, MediaKind, MetadataProvider, ProviderId, ProviderMetadata};

const API_ORIGIN: &str = "https://api4.thetvdb.com/v4";
const ARTWORK_ORIGIN: &str = "https://artworks.thetvdb.com/banners/";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BODY_BYTES: u64 = 2 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_URL_BYTES: usize = 4096;
const MAX_KEY_BYTES: usize = 256;
const MAX_TITLE_BYTES: usize = 1024;
const MAX_RETRIES: u32 = 2;
const RETRY_BASE: Duration = Duration::from_millis(100);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(2);
/// Tokens are valid far longer, but a conservative TTL forces periodic re-auth.
const TOKEN_TTL: Duration = Duration::from_secs(24 * 60 * 60);

// ---------------------------------------------------------------------------
// Safe errors
// ---------------------------------------------------------------------------

/// Every variant holds only numbers, flags or durations: no key, token, URL,
/// response body or transport message can be echoed through `Debug`/`Display`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TvdbError {
    InvalidCredential,
    InvalidToken,
    InvalidQuery,
    InvalidId,
    UrlTooLong { limit: usize },
    Unauthorized,
    NotFound,
    RateLimited { retry_after: Option<Duration> },
    Server { status: u16 },
    RedirectBlocked,
    UnexpectedStatus { status: u16 },
    Timeout,
    Transport,
    BodyTooLarge { limit: usize },
    InvalidJson,
}

impl fmt::Display for TvdbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCredential => f.write_str("invalid TVDB credential"),
            Self::InvalidToken => f.write_str("TVDB returned an invalid bearer token"),
            Self::InvalidQuery => f.write_str("invalid TVDB search title"),
            Self::InvalidId => f.write_str("TVDB ID must be a positive integer"),
            Self::UrlTooLong { limit } => {
                write!(f, "TVDB request URL exceeds the {limit}-byte limit")
            }
            Self::Unauthorized => f.write_str("TVDB rejected the credentials"),
            Self::NotFound => f.write_str("TVDB resource was not found"),
            Self::RateLimited { .. } => f.write_str("TVDB rate limit exceeded"),
            Self::Server { status } => write!(f, "TVDB server returned HTTP {status}"),
            Self::RedirectBlocked => f.write_str("TVDB redirects are blocked"),
            Self::UnexpectedStatus { status } => write!(f, "TVDB returned HTTP {status}"),
            Self::Timeout => f.write_str("TVDB request timed out"),
            Self::Transport => f.write_str("TVDB transport failed"),
            Self::BodyTooLarge { limit } => {
                write!(f, "TVDB response body exceeds the {limit}-byte limit")
            }
            Self::InvalidJson => f.write_str("TVDB returned malformed JSON"),
        }
    }
}

impl std::error::Error for TvdbError {}

// ---------------------------------------------------------------------------
// Transport boundary
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TvdbMethod {
    Get,
    Post,
}

/// A request description. `bearer` and `body` may carry secrets, so `Debug`
/// deliberately redacts them.
#[derive(Clone)]
pub struct TvdbRequest {
    pub method: TvdbMethod,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub bearer: Option<String>,
    pub body: Option<String>,
}

impl fmt::Debug for TvdbRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TvdbRequest")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("query", &self.query)
            .field("bearer", &self.bearer.as_ref().map(|_| "[redacted]"))
            .field("body", &self.body.as_ref().map(|_| "[redacted]"))
            .finish()
    }
}

impl TvdbRequest {
    fn get(path: &str, query: Vec<(String, String)>) -> Self {
        Self {
            method: TvdbMethod::Get,
            path: path.to_owned(),
            query,
            bearer: None,
            body: None,
        }
    }

    fn post(path: &str, body: String) -> Self {
        Self {
            method: TvdbMethod::Post,
            path: path.to_owned(),
            query: Vec::new(),
            bearer: None,
            body: Some(body),
        }
    }

    fn with_bearer(mut self, token: String) -> Self {
        self.bearer = Some(token);
        self
    }
}

/// Status/headers/bytes from one HTTP round trip. The body is hidden in
/// `Debug` so a test response can never leak through an assertion failure.
pub struct TvdbResponse {
    pub status: u16,
    pub retry_after: Option<Duration>,
    pub body: Vec<u8>,
}

impl fmt::Debug for TvdbResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TvdbResponse")
            .field("status", &self.status)
            .field("retry_after", &self.retry_after)
            .field("body_len", &self.body.len())
            .finish()
    }
}

/// Single HTTP boundary. Implementations must not follow redirects.
pub trait TvdbTransport: Send + Sync {
    fn send(&self, request: &TvdbRequest) -> Result<TvdbResponse, TvdbError>;
}

/// Production transport: one agent, fixed origin, no redirects, bounded body.
pub struct UreqTransport {
    agent: ureq::Agent,
}

impl fmt::Debug for UreqTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UreqTransport")
            .field("origin", &API_ORIGIN)
            .finish_non_exhaustive()
    }
}

impl UreqTransport {
    fn new() -> Self {
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .https_only(true)
            .http_status_as_error(false)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(TOTAL_TIMEOUT))
            .max_response_header_size(MAX_HEADER_BYTES)
            .build()
            .into();
        Self { agent }
    }
}

impl TvdbTransport for UreqTransport {
    fn send(&self, request: &TvdbRequest) -> Result<TvdbResponse, TvdbError> {
        let url = format!("{API_ORIGIN}{}", request.path);
        check_url_length(&url, &request.query)?;
        let query: Vec<(&str, &str)> = request
            .query
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();

        let response = match request.method {
            TvdbMethod::Get => {
                let mut builder = self.agent.get(&url);
                if let Some(token) = &request.bearer {
                    builder = builder.header("Authorization", format!("Bearer {token}"));
                }
                builder.query_pairs(query).call().map_err(transport_error)?
            }
            TvdbMethod::Post => {
                let mut builder = self.agent.post(&url);
                if let Some(token) = &request.bearer {
                    builder = builder.header("Authorization", format!("Bearer {token}"));
                }
                builder
                    .query_pairs(query)
                    .content_type("application/json")
                    .send(request.body.clone().unwrap_or_default())
                    .map_err(transport_error)?
            }
        };

        let status = response.status().as_u16();
        let retry_after = parse_retry_after(response.headers());
        let body = response
            .into_body()
            .into_with_config()
            .limit(MAX_BODY_BYTES)
            .read_to_string()
            .map_err(transport_error)?;
        Ok(TvdbResponse {
            status,
            retry_after,
            body: body.into_bytes(),
        })
    }
}

fn check_url_length(url: &str, query: &[(String, String)]) -> Result<(), TvdbError> {
    let encoded = |name: &str, value: &str| name.len() + 1 + value.len() * 3 + 1;
    let length = url.len()
        + 1
        + query
            .iter()
            .map(|(name, value)| encoded(name, value))
            .sum::<usize>();
    if length > MAX_URL_BYTES {
        Err(TvdbError::UrlTooLong {
            limit: MAX_URL_BYTES,
        })
    } else {
        Ok(())
    }
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let seconds = headers
        .get("retry-after")?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(Duration::from_secs(seconds.min(MAX_RETRY_DELAY.as_secs())))
}

fn transport_error(error: ureq::Error) -> TvdbError {
    match error {
        ureq::Error::Timeout(_) => TvdbError::Timeout,
        ureq::Error::BodyExceedsLimit(_) => TvdbError::BodyTooLarge {
            limit: MAX_BODY_BYTES as usize,
        },
        ureq::Error::Io(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) =>
        {
            TvdbError::Timeout
        }
        _ => TvdbError::Transport,
    }
}

// ---------------------------------------------------------------------------
// Credentials and client
// ---------------------------------------------------------------------------

/// Caller-owned keys. Both values stay in memory only until the login body is
/// built; no `Debug` surface exposes them.
pub struct TvdbCredentials {
    api_key: String,
    user_key: String,
}

impl TvdbCredentials {
    pub fn new(api_key: impl Into<String>, user_key: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            user_key: user_key.into(),
        }
    }
}

impl fmt::Debug for TvdbCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TvdbCredentials")
            .field("api_key", &"[redacted]")
            .field("user_key", &"[redacted]")
            .finish()
    }
}

#[derive(Serialize)]
struct LoginBody<'a> {
    apikey: &'a str,
    userkey: &'a str,
}

#[derive(Deserialize)]
struct LoginData {
    token: String,
}

struct CachedToken {
    secret: String,
    expires_at: Instant,
}

impl fmt::Debug for CachedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedToken")
            .field("secret", &"[redacted]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Reusable, `Send + Sync` blocking client. Callers run it off the UI thread.
pub struct TvdbClient {
    credentials: TvdbCredentials,
    transport: Box<dyn TvdbTransport>,
    token: Mutex<Option<CachedToken>>,
    total_timeout: Duration,
    token_ttl: Duration,
    retry_base: Duration,
}

impl fmt::Debug for TvdbClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TvdbClient")
            .field("credentials", &self.credentials)
            .field("token", &self.token)
            .finish_non_exhaustive()
    }
}

impl TvdbClient {
    pub fn new(credentials: TvdbCredentials) -> Result<Self, TvdbError> {
        Self::with_transport(credentials, Box::new(UreqTransport::new()))
    }

    pub fn with_transport(
        credentials: TvdbCredentials,
        transport: Box<dyn TvdbTransport>,
    ) -> Result<Self, TvdbError> {
        if !valid_secret(&credentials.api_key) || !valid_secret(&credentials.user_key) {
            return Err(TvdbError::InvalidCredential);
        }
        Ok(Self {
            credentials,
            transport,
            token: Mutex::new(None),
            total_timeout: TOTAL_TIMEOUT,
            token_ttl: TOKEN_TTL,
            retry_base: RETRY_BASE,
        })
    }

    /// Log in now and cache the bearer token. Normally callers let the first
    /// request do this lazily.
    pub fn login(&self) -> Result<(), TvdbError> {
        self.login_token().map(|_| ())
    }

    fn login_token(&self) -> Result<String, TvdbError> {
        let body = serde_json::to_string(&LoginBody {
            apikey: &self.credentials.api_key,
            userkey: &self.credentials.user_key,
        })
        .map_err(|_| TvdbError::Transport)?;
        let response = self.raw_call(TvdbRequest::post("/login", body))?;
        let login: LoginData = parse_data(&response)?;
        let token = login.token;
        if !valid_secret(&token) {
            return Err(TvdbError::InvalidToken);
        }
        let expires_at = Instant::now() + self.token_ttl;
        *self.token.lock().map_err(|_| TvdbError::Transport)? = Some(CachedToken {
            secret: token.clone(),
            expires_at,
        });
        Ok(token)
    }

    fn cached_token(&self) -> Result<String, TvdbError> {
        let valid = {
            let guard = self.token.lock().map_err(|_| TvdbError::Transport)?;
            guard
                .as_ref()
                .filter(|cached| Instant::now() < cached.expires_at)
                .map(|cached| cached.secret.clone())
        };
        match valid {
            Some(token) => Ok(token),
            None => self.login_token(),
        }
    }

    fn clear_token(&self) {
        if let Ok(mut guard) = self.token.lock() {
            *guard = None;
        }
    }

    /// One request with status classification and bounded retries. A 401 is
    /// reported upward so authenticated calls can refresh exactly once.
    fn raw_call(&self, request: TvdbRequest) -> Result<Vec<u8>, TvdbError> {
        let deadline = Instant::now() + self.total_timeout;
        let mut retries = 0_u32;
        loop {
            if Instant::now() >= deadline {
                return Err(TvdbError::Timeout);
            }
            let response = self.transport.send(&request)?;
            match response.status {
                200..=299 => {
                    if response.body.len() as u64 > MAX_BODY_BYTES {
                        return Err(TvdbError::BodyTooLarge {
                            limit: MAX_BODY_BYTES as usize,
                        });
                    }
                    return Ok(response.body);
                }
                401 => return Err(TvdbError::Unauthorized),
                404 => return Err(TvdbError::NotFound),
                429 if retries < MAX_RETRIES => {
                    self.backoff(retries, response.retry_after, deadline);
                    retries += 1;
                }
                429 => {
                    return Err(TvdbError::RateLimited {
                        retry_after: response.retry_after,
                    });
                }
                500..=599 if retries < MAX_RETRIES => {
                    self.backoff(retries, None, deadline);
                    retries += 1;
                }
                500..=599 => {
                    return Err(TvdbError::Server {
                        status: response.status,
                    })
                }
                300..=399 => return Err(TvdbError::RedirectBlocked),
                _ => {
                    return Err(TvdbError::UnexpectedStatus {
                        status: response.status,
                    })
                }
            }
        }
    }

    fn backoff(&self, attempt: u32, retry_after: Option<Duration>, deadline: Instant) {
        let delay = retry_after
            .unwrap_or_else(|| self.retry_base.saturating_mul(1_u32 << attempt))
            .min(MAX_RETRY_DELAY);
        let remaining = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(delay.min(remaining));
    }

    fn authed_call(&self, path: &str, query: Vec<(String, String)>) -> Result<Vec<u8>, TvdbError> {
        let token = self.cached_token()?;
        let request = TvdbRequest::get(path, query).with_bearer(token);
        match self.raw_call(request.clone()) {
            Ok(body) => Ok(body),
            Err(TvdbError::Unauthorized) => {
                self.clear_token();
                let fresh = self.login_token()?;
                self.raw_call(request.with_bearer(fresh))
            }
            Err(error) => Err(error),
        }
    }

    /// `GET /search` filtered to series.
    pub fn search_series(
        &self,
        title: &str,
        year: Option<i32>,
    ) -> Result<Vec<SearchHit>, TvdbError> {
        self.search("series", title, year)
    }

    /// `GET /search` filtered to movies.
    pub fn search_movies(
        &self,
        title: &str,
        year: Option<i32>,
    ) -> Result<Vec<SearchHit>, TvdbError> {
        self.search("movies", title, year)
    }

    fn search(
        &self,
        kind: &str,
        title: &str,
        year: Option<i32>,
    ) -> Result<Vec<SearchHit>, TvdbError> {
        check_title(title)?;
        let mut query = vec![
            ("query".to_owned(), title.to_owned()),
            ("type".to_owned(), kind.to_owned()),
        ];
        if let Some(year) = year {
            query.push(("year".to_owned(), year.to_string()));
        }
        let body = self.authed_call("/search", query)?;
        parse_data(&body)
    }

    /// Series details including the `episodes` and `seasons` arrays.
    pub fn series_extended(&self, id: u64) -> Result<SeriesExtended, TvdbError> {
        check_id(id)?;
        let query = vec![("extended".to_owned(), "episodes".to_owned())];
        let body = self.authed_call(&format!("/series/{id}/extended"), query)?;
        parse_data(&body)
    }

    /// Artwork records for a series; each exposes a fixed-CDN URL.
    pub fn series_artworks(&self, id: u64) -> Result<Vec<Artwork>, TvdbError> {
        check_id(id)?;
        let body = self.authed_call(&format!("/series/{id}/artworks"), Vec::new())?;
        parse_data(&body)
    }

    pub fn movie_details(&self, id: u64) -> Result<MovieDetails, TvdbError> {
        check_id(id)?;
        let body = self.authed_call(&format!("/movies/{id}"), Vec::new())?;
        parse_data(&body)
    }

    /// Absolute URL on TVDB's fixed artwork CDN.
    pub fn artwork_url(file_name: &str) -> String {
        format!(
            "{ARTWORK_ORIGIN}{}",
            file_name.trim().trim_start_matches('/')
        )
    }

    /// Map a provider-independent query onto TVDB search results.
    pub fn metadata_search(
        &self,
        query: &crate::metadata::MetadataQuery,
    ) -> Result<Vec<ProviderMetadata>, TvdbError> {
        let title = query.title.as_deref().ok_or(TvdbError::InvalidQuery)?;
        let hits = match query.kind {
            MediaKind::Movie => self.search_movies(title, query.year)?,
            MediaKind::Tv => self.search_series(title, query.year)?,
        };
        Ok(hits.into_iter().map(ProviderMetadata::from).collect())
    }

    /// Fetch details for a TVDB external id, mapped into the shared model.
    pub fn metadata_details(&self, id: &ExternalId) -> Result<ProviderMetadata, TvdbError> {
        if id.provider != ProviderId::Tvdb {
            return Err(TvdbError::InvalidId);
        }
        let numeric: u64 = id.value.trim().parse().map_err(|_| TvdbError::InvalidId)?;
        check_id(numeric)?;
        match id.kind {
            MediaKind::Movie => Ok(self.movie_details(numeric)?.into()),
            MediaKind::Tv => Ok(self.series_extended(numeric)?.into()),
        }
    }
}

impl MetadataProvider for TvdbClient {
    fn provider_id(&self) -> ProviderId {
        ProviderId::Tvdb
    }

    fn search(
        &self,
        query: &crate::metadata::MetadataQuery,
    ) -> Result<Vec<ProviderMetadata>, String> {
        self.metadata_search(query)
            .map_err(|error| error.to_string())
    }

    fn details(&self, external_id: &ExternalId) -> Result<ProviderMetadata, String> {
        self.metadata_details(external_id)
            .map_err(|error| error.to_string())
    }
}

fn valid_secret(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= MAX_KEY_BYTES && !value.chars().any(char::is_control)
}

fn check_title(title: &str) -> Result<(), TvdbError> {
    if valid_secret(title) && title.len() <= MAX_TITLE_BYTES {
        Ok(())
    } else {
        Err(TvdbError::InvalidQuery)
    }
}

fn check_id(id: u64) -> Result<(), TvdbError> {
    if id == 0 {
        Err(TvdbError::InvalidId)
    } else {
        Ok(())
    }
}

#[derive(Deserialize)]
struct Envelope<T> {
    data: T,
}

fn parse_data<T: DeserializeOwned>(body: &[u8]) -> Result<T, TvdbError> {
    if body.len() as u64 > MAX_BODY_BYTES {
        return Err(TvdbError::BodyTooLarge {
            limit: MAX_BODY_BYTES as usize,
        });
    }
    let envelope: Envelope<T> = serde_json::from_slice(body).map_err(|_| TvdbError::InvalidJson)?;
    Ok(envelope.data)
}

// ---------------------------------------------------------------------------
// TVDB-specific model
// ---------------------------------------------------------------------------

/// TVDB returns years as either a number or a string; normalize both forms.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum TvdbYear {
    Number(i64),
    Text(String),
}

fn year_number(value: Option<&TvdbYear>) -> Option<i32> {
    match value? {
        TvdbYear::Number(number) => i32::try_from(*number).ok(),
        TvdbYear::Text(text) => {
            let text = text.trim();
            text.parse::<i32>()
                .ok()
                .or_else(|| text.get(..4)?.parse::<i32>().ok())
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SearchHit {
    pub id: u64,
    pub name: Option<String>,
    pub year: Option<TvdbYear>,
    pub overview: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub image: Option<String>,
    pub poster: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Episode {
    pub id: u64,
    pub episode_name: Option<String>,
    pub season_number: Option<u32>,
    pub episode_number: Option<u32>,
    pub aired: Option<String>,
    pub overview: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Season {
    pub id: u64,
    pub season_number: Option<u32>,
    pub season_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SeriesExtended {
    pub id: u64,
    pub name: Option<String>,
    pub year: Option<TvdbYear>,
    pub overview: Option<String>,
    pub image: Option<String>,
    #[serde(default)]
    pub genres: Vec<String>,
    #[serde(default)]
    pub episodes: Vec<Episode>,
    #[serde(default)]
    pub seasons: Vec<Season>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MovieDetails {
    pub id: u64,
    pub name: Option<String>,
    pub year: Option<TvdbYear>,
    pub overview: Option<String>,
    pub image: Option<String>,
    #[serde(default)]
    pub genres: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Artwork {
    pub id: u64,
    #[serde(rename = "fileName")]
    pub file_name: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<u32>,
}

impl Artwork {
    pub fn url(&self) -> Option<String> {
        self.file_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .map(TvdbClient::artwork_url)
    }
}

fn media_kind(value: Option<&str>) -> MediaKind {
    match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("movie") | Some("movies") => MediaKind::Movie,
        _ => MediaKind::Tv,
    }
}

/// Keep the provider-relative file name so the enrichment layer can resolve it
/// later, whether TVDB sent a bare path or a full CDN URL.
fn relative_artwork(value: Option<String>) -> Option<String> {
    let value = value?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
}

fn external_id(kind: MediaKind, id: u64) -> ExternalId {
    ExternalId::new(ProviderId::Tvdb, kind, id.to_string())
}

impl From<SearchHit> for ProviderMetadata {
    fn from(hit: SearchHit) -> Self {
        let kind = media_kind(hit.kind.as_deref());
        Self {
            external_id: external_id(kind, hit.id),
            title: hit.name,
            original_title: None,
            year: year_number(hit.year.as_ref()),
            overview: hit.overview,
            genres: Vec::new(),
            poster_path: relative_artwork(hit.image.or(hit.poster)),
            backdrop_path: None,
        }
    }
}

impl From<SeriesExtended> for ProviderMetadata {
    fn from(series: SeriesExtended) -> Self {
        Self {
            external_id: external_id(MediaKind::Tv, series.id),
            title: series.name,
            original_title: None,
            year: year_number(series.year.as_ref()),
            overview: series.overview,
            genres: series.genres,
            poster_path: relative_artwork(series.image),
            backdrop_path: None,
        }
    }
}

impl From<MovieDetails> for ProviderMetadata {
    fn from(movie: MovieDetails) -> Self {
        Self {
            external_id: external_id(MediaKind::Movie, movie.id),
            title: movie.name,
            original_title: None,
            year: year_number(movie.year.as_ref()),
            overview: movie.overview,
            genres: movie.genres,
            poster_path: relative_artwork(movie.image),
            backdrop_path: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Arc;

    use serde_json::json;

    use super::*;

    const API_KEY: &str = "TVDB-api-key-secret-do-not-log";
    const USER_KEY: &str = "TVDB-user-key-secret-do-not-log";
    const TOKEN: &str = "tvdb-bearer-token-secret-do-not-log";
    const FRESH: &str = "tvdb-fresh-token-secret-do-not-log";

    #[derive(Clone)]
    struct MockTransport {
        responses: Arc<Mutex<VecDeque<TvdbResponse>>>,
        requests: Arc<Mutex<Vec<TvdbRequest>>>,
    }

    impl MockTransport {
        fn new(responses: Vec<TvdbResponse>) -> Self {
            Self {
                responses: Arc::new(Mutex::new(VecDeque::from(responses))),
                requests: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn requests(&self) -> Vec<TvdbRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl TvdbTransport for MockTransport {
        fn send(&self, request: &TvdbRequest) -> Result<TvdbResponse, TvdbError> {
            self.requests.lock().unwrap().push(request.clone());
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .ok_or(TvdbError::Transport)
        }
    }

    fn response(status: u16, body: Vec<u8>, retry_after: Option<Duration>) -> TvdbResponse {
        TvdbResponse {
            status,
            retry_after,
            body,
        }
    }

    fn ok(value: serde_json::Value) -> TvdbResponse {
        response(200, value.to_string().into_bytes(), None)
    }

    fn login(token: &str) -> TvdbResponse {
        ok(json!({ "data": { "token": token } }))
    }

    fn unauthorized() -> TvdbResponse {
        response(401, b"denied".to_vec(), None)
    }

    fn hits(name: &str, kind: &str) -> TvdbResponse {
        ok(json!({ "data": [{
            "id": 1396,
            "name": name,
            "year": "2008",
            "overview": "A chemistry teacher.",
            "type": kind,
            "image": "https://artworks.thetvdb.com/banners/posters/1396.jpg"
        }] }))
    }

    fn series_extended() -> TvdbResponse {
        ok(json!({ "data": {
            "id": 1396,
            "name": "Breaking Bad",
            "year": "2008",
            "overview": "A chemistry teacher.",
            "image": "/posters/1396.jpg",
            "genres": ["Drama", "Crime"],
            "seasons": [{ "id": 7, "season_number": 1, "season_name": "Season 1" }],
            "episodes": [{
                "id": 42,
                "episode_name": "Pilot",
                "season_number": 1,
                "episode_number": 1,
                "aired": "2008-01-20",
                "overview": "Pilot overview"
            }]
        } }))
    }

    fn artworks() -> TvdbResponse {
        ok(json!({ "data": [{ "id": 9, "fileName": "/posters/1396.jpg", "type": 1 }] }))
    }

    fn client(responses: Vec<TvdbResponse>) -> (TvdbClient, MockTransport) {
        let transport = MockTransport::new(responses);
        let mut client = TvdbClient::with_transport(
            TvdbCredentials::new(API_KEY, USER_KEY),
            Box::new(transport.clone()),
        )
        .unwrap();
        client.retry_base = Duration::ZERO;
        (client, transport)
    }

    #[test]
    fn login_caches_token_and_never_leaks_secrets_in_debug() {
        let (client, transport) = client(vec![
            login(TOKEN),
            hits("Breaking Bad", "series"),
            hits("Breaking Bad", "series"),
        ]);
        client.search_series("Breaking Bad", None).unwrap();
        client.search_series("Breaking Bad", None).unwrap();
        assert_eq!(transport.requests().len(), 3);

        let request = &transport.requests()[0];
        assert_eq!(request.method, TvdbMethod::Post);
        assert_eq!(request.path, "/login");
        assert!(request.bearer.is_none());
        let body = request.body.as_deref().unwrap();
        assert!(body.contains("apikey"));
        assert!(body.contains("userkey"));

        let public_response = response(200, API_KEY.as_bytes().to_vec(), None);
        for surface in [
            format!("{client:?}"),
            format!("{:?}", client.credentials),
            format!("{request:?}"),
            format!("{public_response:?}"),
            format!("{:?}", TvdbError::Unauthorized),
        ] {
            assert!(!surface.contains(API_KEY));
            assert!(!surface.contains(USER_KEY));
            assert!(!surface.contains(TOKEN));
        }
        assert!(!format!("{:?}", TvdbCredentials::new(API_KEY, USER_KEY)).contains(API_KEY));
    }

    #[test]
    fn an_expired_token_triggers_a_fresh_login() {
        let (client, transport) = client(vec![
            login(TOKEN),
            login(TOKEN),
            hits("Breaking Bad", "series"),
        ]);
        client.login().unwrap();
        {
            let mut guard = client.token.lock().unwrap();
            guard.as_mut().unwrap().expires_at = Instant::now() - Duration::from_secs(1);
        }
        let found = client.search_series("Breaking Bad", Some(2008)).unwrap();
        assert_eq!(found.len(), 1);
        let requests = transport.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2].bearer.as_deref(), Some(TOKEN));
    }

    #[test]
    fn unauthorized_refreshes_the_token_once_then_succeeds() {
        let (client, transport) = client(vec![
            login(TOKEN),
            unauthorized(),
            login(FRESH),
            hits("Breaking Bad", "series"),
        ]);
        assert_eq!(client.search_series("Breaking Bad", None).unwrap().len(), 1);
        let requests = transport.requests();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[1].path, "/search");
        assert_eq!(requests[1].bearer.as_deref(), Some(TOKEN));
        assert_eq!(requests[3].bearer.as_deref(), Some(FRESH));
    }

    #[test]
    fn repeated_unauthorized_stops_after_one_refresh() {
        let (client, transport) = client(vec![
            login(TOKEN),
            unauthorized(),
            login(FRESH),
            unauthorized(),
        ]);
        assert_eq!(
            client.search_series("Breaking Bad", None).unwrap_err(),
            TvdbError::Unauthorized
        );
        assert_eq!(transport.requests().len(), 4);
    }

    #[test]
    fn search_and_details_use_fixed_paths_and_map_to_provider_metadata() {
        let (client, transport) = client(vec![
            login(TOKEN),
            hits("Breaking Bad", "series"),
            hits("The Matrix", "movie"),
            series_extended(),
            artworks(),
        ]);

        let shows = client.search_series("Breaking & Bad", Some(2008)).unwrap();
        assert_eq!(shows.len(), 1);
        assert_eq!(shows[0].name.as_deref(), Some("Breaking Bad"));
        let movies = client.search_movies("The Matrix", Some(1999)).unwrap();
        assert_eq!(movies.len(), 1);
        assert_eq!(
            ProviderMetadata::from(movies[0].clone()).external_id.kind,
            MediaKind::Movie
        );

        let details = client.series_extended(1396).unwrap();
        assert_eq!(details.episodes[0].episode_name.as_deref(), Some("Pilot"));
        assert_eq!(details.episodes[0].season_number, Some(1));
        assert_eq!(details.seasons.len(), 1);
        let metadata = ProviderMetadata::from(details);
        assert_eq!(
            metadata.external_id,
            ExternalId::new(ProviderId::Tvdb, MediaKind::Tv, "1396")
        );
        assert_eq!(metadata.year, Some(2008));
        assert_eq!(metadata.genres, ["Drama", "Crime"]);
        assert_eq!(metadata.poster_path.as_deref(), Some("1396.jpg"));

        let art = client.series_artworks(1396).unwrap();
        assert_eq!(
            art[0].url().as_deref(),
            Some("https://artworks.thetvdb.com/banners/posters/1396.jpg")
        );

        let requests = transport.requests();
        assert_eq!(requests.len(), 5);
        assert_eq!(requests[1].path, "/search");
        assert_eq!(
            requests[1].query,
            vec![
                ("query".to_owned(), "Breaking & Bad".to_owned()),
                ("type".to_owned(), "series".to_owned()),
                ("year".to_owned(), "2008".to_owned()),
            ]
        );
        assert_eq!(
            requests[2].query[1],
            ("type".to_owned(), "movies".to_owned())
        );
        assert_eq!(requests[3].path, "/series/1396/extended");
        assert_eq!(
            requests[3].query[0],
            ("extended".to_owned(), "episodes".to_owned())
        );
        assert_eq!(requests[4].path, "/series/1396/artworks");
        assert!(requests
            .iter()
            .skip(1)
            .all(|request| request.bearer.as_deref() == Some(TOKEN)));
    }

    #[test]
    fn metadata_provider_boundary_maps_queries_and_external_ids() {
        let (client, _) = client(vec![
            login(TOKEN),
            hits("Breaking Bad", "series"),
            series_extended(),
        ]);
        let query = crate::metadata::MetadataQuery {
            kind: MediaKind::Tv,
            title: Some("Breaking Bad".to_owned()),
            year: Some(2008),
            external_ids: Vec::new(),
        };
        let found = <TvdbClient as MetadataProvider>::search(&client, &query).unwrap();
        assert_eq!(found[0].external_id.provider, ProviderId::Tvdb);
        assert_eq!(found[0].external_id.kind, MediaKind::Tv);
        let details =
            <TvdbClient as MetadataProvider>::details(&client, &found[0].external_id).unwrap();
        assert_eq!(details.external_id.value, "1396");
        assert_eq!(details.year, Some(2008));
        assert_eq!(
            <TvdbClient as MetadataProvider>::provider_id(&client),
            ProviderId::Tvdb
        );
    }

    #[test]
    fn malformed_json_is_a_redacted_typed_error() {
        let (client, _) = client(vec![
            login(TOKEN),
            response(200, b"not json".to_vec(), None),
        ]);
        let error = client.search_series("Breaking Bad", None).unwrap_err();
        assert_eq!(error, TvdbError::InvalidJson);
        assert!(!format!("{error:?}").contains(TOKEN));
        assert!(!error.to_string().contains(TOKEN));
    }

    #[test]
    fn oversized_body_is_rejected_before_parsing() {
        let (client, _) = client(vec![
            login(TOKEN),
            response(200, vec![b' '; MAX_BODY_BYTES as usize + 1], None),
        ]);
        assert_eq!(
            client.search_series("Breaking Bad", None).unwrap_err(),
            TvdbError::BodyTooLarge {
                limit: MAX_BODY_BYTES as usize
            }
        );
    }

    #[test]
    fn rate_limit_is_retried_with_bounded_backoff() {
        let (client, transport) = client(vec![
            login(TOKEN),
            response(429, Vec::new(), Some(Duration::ZERO)),
            hits("Breaking Bad", "series"),
        ]);
        assert_eq!(client.search_series("Breaking Bad", None).unwrap().len(), 1);
        assert_eq!(transport.requests().len(), 3);
    }

    #[test]
    fn rate_limit_stops_after_the_retry_limit() {
        let (client, transport) = client(vec![
            login(TOKEN),
            response(429, Vec::new(), Some(Duration::ZERO)),
            response(429, Vec::new(), Some(Duration::ZERO)),
            response(429, Vec::new(), Some(Duration::ZERO)),
        ]);
        assert_eq!(
            client.search_series("Breaking Bad", None).unwrap_err(),
            TvdbError::RateLimited {
                retry_after: Some(Duration::ZERO)
            }
        );
        assert_eq!(transport.requests().len(), 4);
    }

    #[test]
    fn foreign_redirect_is_blocked_without_a_second_request() {
        let mut redirect = response(302, Vec::new(), None);
        redirect.body = b"http://evil.example/steal?token=".to_vec();
        let (client, transport) = client(vec![login(TOKEN), redirect]);
        let error = client.search_series("Breaking Bad", None).unwrap_err();
        assert_eq!(error, TvdbError::RedirectBlocked);
        assert_eq!(transport.requests().len(), 2);
        assert!(!format!("{error:?}").contains("evil.example"));
    }

    #[test]
    fn invalid_inputs_fail_before_any_request() {
        let empty_transport = MockTransport::new(Vec::new());
        assert_eq!(
            TvdbClient::with_transport(
                TvdbCredentials::new("", USER_KEY),
                Box::new(empty_transport)
            )
            .unwrap_err(),
            TvdbError::InvalidCredential
        );

        let (client, transport) = client(Vec::new());
        assert_eq!(
            client.search_series("", None).unwrap_err(),
            TvdbError::InvalidQuery
        );
        assert_eq!(
            client
                .metadata_details(&ExternalId::new(ProviderId::Tmdb, MediaKind::Tv, "1"))
                .unwrap_err(),
            TvdbError::InvalidId
        );
        assert_eq!(
            client
                .metadata_details(&ExternalId::new(ProviderId::Tvdb, MediaKind::Tv, "abc"))
                .unwrap_err(),
            TvdbError::InvalidId
        );
        assert_eq!(transport.requests().len(), 0);
    }

    #[test]
    fn production_client_targets_the_fixed_https_origin() {
        assert_eq!(API_ORIGIN, "https://api4.thetvdb.com/v4");
        assert_eq!(
            TvdbClient::artwork_url("posters/1.jpg"),
            "https://artworks.thetvdb.com/banners/posters/1.jpg"
        );
        let client = TvdbClient::new(TvdbCredentials::new(API_KEY, USER_KEY)).unwrap();
        assert!(!format!("{client:?}").contains(API_KEY));
        assert!(!format!("{client:?}").contains(USER_KEY));
    }
}

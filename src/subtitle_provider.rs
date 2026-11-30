//! UI-free OpenSubtitles REST v1 client: login-free subtitle search and download.
//!
//! The API key is passed in by the caller and held only in memory; this module
//! never persists it and never logs keys, URLs or response bodies. Errors are
//! typed and sanitized so they are safe to display or write to diagnostics.
//! HTTP work is isolated behind [`SubtitleTransport`] so tests use no sockets.

use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use serde_json::Value;

use crate::subtitle_search::{self, SubtitleFormat, TextEncoding};

const API_ORIGIN: &str = "https://api.opensubtitles.com";
const API_BASE: &str = "/api/v1";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_JSON_BYTES: u64 = 2 * 1024 * 1024;
const MAX_DOWNLOAD_BYTES: u64 = 8 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_URL_BYTES: usize = 4096;
const MAX_API_KEY_BYTES: usize = 256;
const MAX_USER_AGENT_BYTES: usize = 128;
const MAX_QUERY_BYTES: usize = 512;
const MAX_LANGUAGE_BYTES: usize = 16;
const MAX_FILE_NAME_BYTES: usize = 180;
const MAX_RESULTS: usize = 100;
const MAX_RETRIES: u32 = 2;
const MAX_RETRY_DELAY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleProviderError {
    InvalidApiKey,
    InvalidUserAgent,
    InvalidQuery,
    InvalidLanguage,
    InvalidFileId,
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
    InvalidLink,
    UnsupportedCompression(&'static str),
    InvalidSubtitle,
    CacheWrite,
    HashRead,
}

impl fmt::Display for SubtitleProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidApiKey => f.write_str("invalid OpenSubtitles API key"),
            Self::InvalidUserAgent => f.write_str("invalid OpenSubtitles User-Agent"),
            Self::InvalidQuery => f.write_str("invalid OpenSubtitles search query"),
            Self::InvalidLanguage => f.write_str("invalid OpenSubtitles language"),
            Self::InvalidFileId => f.write_str("OpenSubtitles file id must be greater than zero"),
            Self::UrlTooLong { limit } => {
                write!(
                    f,
                    "OpenSubtitles request URL exceeds the {limit}-byte limit"
                )
            }
            Self::Unauthorized => f.write_str("OpenSubtitles rejected the API key"),
            Self::NotFound => f.write_str("OpenSubtitles subtitle was not found"),
            Self::RateLimited { .. } => f.write_str("OpenSubtitles rate limit exceeded"),
            Self::Server { status } => write!(f, "OpenSubtitles server returned HTTP {status}"),
            Self::RedirectBlocked => f.write_str("OpenSubtitles redirects are blocked"),
            Self::UnexpectedStatus { status } => {
                write!(f, "OpenSubtitles returned HTTP {status}")
            }
            Self::Timeout => f.write_str("OpenSubtitles request timed out"),
            Self::Transport => f.write_str("OpenSubtitles transport failed"),
            Self::BodyTooLarge { limit } => {
                write!(f, "OpenSubtitles response exceeds the {limit}-byte limit")
            }
            Self::InvalidJson => f.write_str("OpenSubtitles returned malformed JSON"),
            Self::InvalidLink => f.write_str("OpenSubtitles returned an unusable download link"),
            Self::UnsupportedCompression(kind) => {
                write!(f, "unsupported subtitle compression: {kind}")
            }
            Self::InvalidSubtitle => f.write_str("downloaded subtitle failed text validation"),
            Self::CacheWrite => f.write_str("could not cache the downloaded subtitle"),
            Self::HashRead => f.write_str("could not read the media file for hashing"),
        }
    }
}

impl std::error::Error for SubtitleProviderError {}

/// OpenSubtitles moviehash: sum of the first and last 64 KiB as little-endian
/// u64 words, plus the file size, modulo 2^64. Only the two ends are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MovieHash {
    pub hash: u64,
    pub bytes: u64,
}

impl MovieHash {
    pub fn from_file(path: &Path) -> Result<Self, SubtitleProviderError> {
        const CHUNK: usize = 64 * 1024;
        let mut file = File::open(path).map_err(|_| SubtitleProviderError::HashRead)?;
        let size = file
            .metadata()
            .map_err(|_| SubtitleProviderError::HashRead)?
            .len();
        if size < (CHUNK * 2) as u64 {
            return Err(SubtitleProviderError::HashRead);
        }
        let mut buf = vec![0_u8; CHUNK];
        let mut sum = size;
        for offset in [0_u64, size - CHUNK as u64] {
            file.seek(SeekFrom::Start(offset))
                .map_err(|_| SubtitleProviderError::HashRead)?;
            let mut read = 0;
            while read < CHUNK {
                let count = file
                    .read(&mut buf[read..])
                    .map_err(|_| SubtitleProviderError::HashRead)?;
                if count == 0 {
                    return Err(SubtitleProviderError::HashRead);
                }
                read += count;
            }
            for pair in buf.as_chunks::<8>().0 {
                sum = sum.wrapping_add(u64::from_le_bytes(*pair));
            }
        }
        Ok(Self {
            hash: sum,
            bytes: size,
        })
    }

    fn hex(self) -> String {
        format!("{:016x}", self.hash)
    }
}

/// Login-free search parameters. `hash` is optional; callers that have not
/// fingerprinted the media simply leave it out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchQuery {
    pub hash: Option<MovieHash>,
    pub filename: String,
    pub language: String,
    pub season: Option<u32>,
    pub episode: Option<u32>,
}

/// One downloadable file from a search result.
#[derive(Debug, Clone, PartialEq)]
pub struct SubtitleResult {
    pub file_id: u64,
    pub language: String,
    pub format: SubtitleFormat,
    pub rating: Option<f32>,
    pub downloads: u64,
    pub file_name: String,
    pub moviehash_match: bool,
}

/// A validated subtitle written into the caller's cache directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadedSubtitle {
    pub path: PathBuf,
    pub file_id: u64,
    pub language: String,
    pub format: SubtitleFormat,
    pub encoding: TextEncoding,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
}

/// Header values can contain the API key, so neither their Debug nor any URL
/// is ever rendered. Production copies every header into the ureq request.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RequestHeaders(Vec<(&'static str, String)>);

impl RequestHeaders {
    pub fn new(headers: Vec<(&'static str, String)>) -> Self {
        Self(headers)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &str)> {
        self.0.iter().map(|(name, value)| (*name, value.as_str()))
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

impl fmt::Debug for RequestHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub url: String,
    pub headers: RequestHeaders,
    pub body: Option<String>,
    pub timeout: Duration,
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &"[redacted]")
            .field("headers", &self.headers)
            .field("body", &"[redacted]")
            .field("timeout", &self.timeout)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

impl fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("headers", &"[redacted]")
            .field("body", &"[redacted]")
            .finish()
    }
}

/// Blocking transport seam. Implementations must not follow redirects and
/// must not log requests; the client handles status codes and body limits.
pub trait SubtitleTransport: Send + Sync {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, SubtitleProviderError>;
}

/// ureq 3 with rustls and TLS verification, no proxy and no redirects.
pub struct UreqTransport {
    agent: ureq::Agent,
}

impl Default for UreqTransport {
    fn default() -> Self {
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .max_response_header_size(MAX_HEADER_BYTES)
            .build()
            .into();
        Self { agent }
    }
}

impl fmt::Debug for UreqTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("UreqTransport")
    }
}

impl SubtitleTransport for UreqTransport {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, SubtitleProviderError> {
        let response = match request.method {
            HttpMethod::Get => {
                let mut builder = self.agent.get(&request.url);
                for (name, value) in request.headers.iter() {
                    builder = builder.header(name, value);
                }
                builder
                    .config()
                    .timeout_global(Some(request.timeout))
                    .build()
                    .call()
                    .map_err(transport_error)?
            }
            HttpMethod::Post => {
                let mut builder = self.agent.post(&request.url);
                for (name, value) in request.headers.iter() {
                    builder = builder.header(name, value);
                }
                builder
                    .config()
                    .timeout_global(Some(request.timeout))
                    .build()
                    .send(request.body.as_deref().unwrap_or_default())
                    .map_err(transport_error)?
            }
        };
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_owned(),
                    value.to_str().unwrap_or_default().to_owned(),
                )
            })
            .collect();
        // ureq transparently decodes gzip and strips Content-Encoding; the
        // client inspects the bytes and any remaining encoding header itself.
        let body = response
            .into_body()
            .into_with_config()
            .limit(MAX_DOWNLOAD_BYTES)
            .read_to_vec()
            .map_err(transport_error)?;
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

fn transport_error(error: ureq::Error) -> SubtitleProviderError {
    match error {
        ureq::Error::Timeout(_) => SubtitleProviderError::Timeout,
        ureq::Error::BodyExceedsLimit(_) => SubtitleProviderError::BodyTooLarge {
            limit: MAX_DOWNLOAD_BYTES as usize,
        },
        ureq::Error::Io(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) =>
        {
            SubtitleProviderError::Timeout
        }
        _ => SubtitleProviderError::Transport,
    }
}

/// Reusable blocking client. `new` uses ureq; `with_transport` injects a seam.
pub struct SubtitleProviderClient {
    api_key: String,
    user_agent: String,
    transport: Box<dyn SubtitleTransport>,
}

impl fmt::Debug for SubtitleProviderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubtitleProviderClient")
            .field("api_key", &"[redacted]")
            .finish_non_exhaustive()
    }
}

impl SubtitleProviderClient {
    pub fn new(
        api_key: impl Into<String>,
        user_agent: impl Into<String>,
    ) -> Result<Self, SubtitleProviderError> {
        Self::with_transport(api_key, user_agent, UreqTransport::default())
    }

    pub fn with_transport(
        api_key: impl Into<String>,
        user_agent: impl Into<String>,
        transport: impl SubtitleTransport + 'static,
    ) -> Result<Self, SubtitleProviderError> {
        let api_key = api_key.into();
        let user_agent = user_agent.into();
        validate_header(&api_key, MAX_API_KEY_BYTES).ok_or(SubtitleProviderError::InvalidApiKey)?;
        validate_header(&user_agent, MAX_USER_AGENT_BYTES)
            .ok_or(SubtitleProviderError::InvalidUserAgent)?;
        Ok(Self {
            api_key,
            user_agent,
            transport: Box::new(transport),
        })
    }

    /// Search subtitles by optional moviehash, file name, language and episode.
    pub fn search(
        &self,
        query: &SearchQuery,
    ) -> Result<Vec<SubtitleResult>, SubtitleProviderError> {
        let url = self.search_url(query)?;
        let request = HttpRequest {
            method: HttpMethod::Get,
            url,
            headers: self.api_headers(),
            body: None,
            timeout: TOTAL_TIMEOUT,
        };
        let response = self.send(&request, MAX_JSON_BYTES)?;
        parse_search(&response.body)
    }

    /// Request a temporary link for `file_id`, fetch it and cache the validated
    /// subtitle under `cache_dir`. The caller owns the key and the directory.
    /// shortcut: every call re-downloads; add a hit check if quota becomes tight.
    pub fn download(
        &self,
        result: &SubtitleResult,
        cache_dir: &Path,
    ) -> Result<DownloadedSubtitle, SubtitleProviderError> {
        if result.file_id == 0 {
            return Err(SubtitleProviderError::InvalidFileId);
        }
        let url = format!("{API_ORIGIN}{API_BASE}/download");
        let mut headers = self.api_headers();
        headers
            .0
            .push(("Content-Type", "application/json".to_owned()));
        let body = format!("{{\"file_id\":{}}}", result.file_id);
        let request = HttpRequest {
            method: HttpMethod::Post,
            url,
            headers,
            body: Some(body),
            timeout: TOTAL_TIMEOUT,
        };
        let response = self.send(&request, MAX_JSON_BYTES)?;
        let value: Value = serde_json::from_slice(&response.body)
            .map_err(|_| SubtitleProviderError::InvalidJson)?;
        let link = value
            .get("link")
            .and_then(Value::as_str)
            .filter(|link| !link.trim().is_empty())
            .ok_or(SubtitleProviderError::InvalidLink)?;
        let link = valid_download_link(link)?;
        let suggested_name = value
            .get("file_name")
            .and_then(Value::as_str)
            .unwrap_or(&result.file_name);

        let link_request = HttpRequest {
            method: HttpMethod::Get,
            url: link,
            headers: RequestHeaders::new(vec![("User-Agent", self.user_agent.clone())]),
            body: None,
            timeout: TOTAL_TIMEOUT,
        };
        let response = self.send(&link_request, MAX_DOWNLOAD_BYTES)?;
        let bytes = decode_download(&response)?;
        let path = cache_path(cache_dir, result, suggested_name);
        let encoding = write_cached(&path, &bytes)?;
        Ok(DownloadedSubtitle {
            path,
            file_id: result.file_id,
            language: result.language.clone(),
            format: result.format,
            encoding,
        })
    }

    fn api_headers(&self) -> RequestHeaders {
        RequestHeaders::new(vec![
            ("Accept", "application/json".to_owned()),
            ("Api-Key", self.api_key.clone()),
            ("User-Agent", self.user_agent.clone()),
        ])
    }

    fn search_url(&self, query: &SearchQuery) -> Result<String, SubtitleProviderError> {
        let mut params: Vec<(&'static str, String)> = Vec::new();
        if let Some(hash) = query.hash {
            params.push(("moviebytesize", hash.bytes.to_string()));
            params.push(("moviehash", hash.hex()));
        }
        let filename = sanitize_text(&query.filename, MAX_QUERY_BYTES)
            .ok_or(SubtitleProviderError::InvalidQuery)?;
        if !filename.is_empty() {
            params.push(("query", filename.to_lowercase()));
        }
        if !query.language.trim().is_empty() {
            let language = normalize_language(&query.language)
                .ok_or(SubtitleProviderError::InvalidLanguage)?;
            params.push(("languages", language));
        }
        if let Some(season) = query.season {
            params.push(("season_number", season.to_string()));
        }
        if let Some(episode) = query.episode {
            params.push(("episode_number", episode.to_string()));
        }
        // OpenSubtitles canonicalises sorted, lowercased parameters with a
        // 301; redirects are disabled, so build the canonical form directly.
        params.sort_by(|left, right| left.0.cmp(right.0));
        let query_string = params
            .iter()
            .map(|(name, value)| format!("{name}={}", encode_component(value)))
            .collect::<Vec<_>>()
            .join("&");
        let url = format!(
            "{API_ORIGIN}{API_BASE}/subtitles{}{query_string}",
            if query_string.is_empty() { "" } else { "?" }
        );
        if url.len() > MAX_URL_BYTES {
            return Err(SubtitleProviderError::UrlTooLong {
                limit: MAX_URL_BYTES,
            });
        }
        Ok(url)
    }

    /// Send with bounded retries for 429 and 5xx; never echo a response body.
    fn send(
        &self,
        request: &HttpRequest,
        body_limit: u64,
    ) -> Result<HttpResponse, SubtitleProviderError> {
        let deadline = Instant::now() + TOTAL_TIMEOUT;
        let mut retries = 0;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(SubtitleProviderError::Timeout);
            }
            let mut attempt = request.clone();
            attempt.timeout = remaining;
            let response = self.transport.send(&attempt)?;
            let status = response.status;
            match status {
                200..=299 => {
                    if response.body.len() as u64 > body_limit {
                        return Err(SubtitleProviderError::BodyTooLarge {
                            limit: body_limit as usize,
                        });
                    }
                    return Ok(response);
                }
                401 | 403 => return Err(SubtitleProviderError::Unauthorized),
                404 => return Err(SubtitleProviderError::NotFound),
                429 if retries < MAX_RETRIES => {
                    let delay = retry_delay(retries, parse_retry_after(&response));
                    sleep_before_retry(delay, deadline);
                    retries += 1;
                }
                429 => {
                    return Err(SubtitleProviderError::RateLimited {
                        retry_after: parse_retry_after(&response),
                    });
                }
                500..=599 if retries < MAX_RETRIES => {
                    sleep_before_retry(retry_delay(retries, None), deadline);
                    retries += 1;
                }
                500..=599 => return Err(SubtitleProviderError::Server { status }),
                300..=399 => return Err(SubtitleProviderError::RedirectBlocked),
                _ => return Err(SubtitleProviderError::UnexpectedStatus { status }),
            }
        }
    }
}

fn validate_header(value: &str, max_bytes: usize) -> Option<()> {
    (!value.trim().is_empty() && value.len() <= max_bytes && !value.chars().any(char::is_control))
        .then_some(())
}

/// Drop controls and trim; API strings are never trusted as paths or URLs.
fn sanitize_text(value: &str, max_bytes: usize) -> Option<String> {
    if value.chars().any(char::is_control) {
        return None;
    }
    let text: String = value.chars().take(max_bytes).collect();
    Some(text.trim().to_owned())
}

fn encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => {
                out.push('%');
                out.push_str(&format!("{byte:02X}"));
            }
        }
    }
    out
}

fn normalize_language(value: &str) -> Option<String> {
    if value.len() > MAX_LANGUAGE_BYTES {
        return None;
    }
    if let Some(code) = subtitle_search::parse_name(value).language {
        return Some(code);
    }
    let lower = value.trim().to_ascii_lowercase();
    ((2..=3).contains(&lower.len()) && lower.bytes().all(|b| b.is_ascii_alphabetic()))
        .then_some(lower)
}

fn parse_retry_after(headers: &HttpResponse) -> Option<Duration> {
    let seconds = headers.header("retry-after")?.trim().parse::<u64>().ok()?;
    Some(Duration::from_secs(seconds.min(MAX_RETRY_DELAY.as_secs())))
}

fn retry_delay(attempt: u32, retry_after: Option<Duration>) -> Duration {
    retry_after
        .unwrap_or(Duration::from_millis(100 * (1_u64 << attempt)))
        .min(MAX_RETRY_DELAY)
}

fn sleep_before_retry(delay: Duration, deadline: Instant) {
    thread::sleep(delay.min(deadline.saturating_duration_since(Instant::now())));
}

/// Accept only HTTPS hosts owned by OpenSubtitles, with no credentials or port.
fn valid_download_link(link: &str) -> Result<String, SubtitleProviderError> {
    if link.len() > MAX_URL_BYTES || link.chars().any(char::is_control) {
        return Err(SubtitleProviderError::InvalidLink);
    }
    let rest = link
        .strip_prefix("https://")
        .ok_or(SubtitleProviderError::InvalidLink)?;
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return Err(SubtitleProviderError::InvalidLink);
    }
    let host = match authority.split_once(':') {
        Some((host, port)) if port.parse::<u16>() == Ok(443) => host,
        Some(_) => return Err(SubtitleProviderError::InvalidLink),
        None => authority.as_str(),
    };
    if host != "opensubtitles.com" && !host.ends_with(".opensubtitles.com") {
        return Err(SubtitleProviderError::InvalidLink);
    }
    Ok(link.to_owned())
}

fn parse_search(body: &[u8]) -> Result<Vec<SubtitleResult>, SubtitleProviderError> {
    let value: Value =
        serde_json::from_slice(body).map_err(|_| SubtitleProviderError::InvalidJson)?;
    let Some(data) = value.get("data").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut results = Vec::new();
    for item in data.iter().take(MAX_RESULTS) {
        let attrs = item.get("attributes").unwrap_or(item);
        let Some(language) = attrs
            .get("language")
            .and_then(Value::as_str)
            .and_then(normalize_language)
        else {
            continue;
        };
        let rating = json_number(attrs.get("rating"))
            .or_else(|| json_number(attrs.get("ratings")))
            .map(|rating| rating.clamp(0.0, 10.0) as f32);
        let downloads = json_number(attrs.get("download_count"))
            .map(|value| value.clamp(0.0, u64::MAX as f64) as u64)
            .unwrap_or_default();
        let moviehash_match = attrs
            .get("moviehash_match")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let files: Vec<&Value> = attrs
            .get("files")
            .and_then(Value::as_array)
            .map(|files| files.iter().take(MAX_RESULTS).collect())
            .unwrap_or_else(|| vec![item]);
        for file in files {
            let Some(file_id) = file
                .get("file_id")
                .or_else(|| attrs.get("file_id"))
                .and_then(json_u64)
                .filter(|id| *id > 0)
            else {
                continue;
            };
            let raw_name = file
                .get("file_name")
                .or_else(|| attrs.get("file_name"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let Some(file_name) = sanitize_file_name(raw_name) else {
                continue;
            };
            let raw_format = attrs
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or(&file_name);
            let format = parse_format(raw_format).or_else(|| parse_format(&file_name));
            let Some(format) = format else { continue };
            results.push(SubtitleResult {
                file_id,
                language: language.clone(),
                format,
                rating,
                downloads,
                file_name,
                moviehash_match,
            });
            if results.len() == MAX_RESULTS {
                return Ok(results);
            }
        }
    }
    Ok(results)
}

fn json_number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64().filter(|value| value.is_finite()),
        Value::String(text) => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite()),
        _ => None,
    }
}

fn json_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn parse_format(value: &str) -> Option<SubtitleFormat> {
    let extension = value
        .rsplit_once('.')
        .map(|(_, extension)| extension)
        .unwrap_or(value)
        .to_ascii_lowercase();
    match extension.as_str() {
        "srt" => Some(SubtitleFormat::Srt),
        "ass" | "ssa" => Some(SubtitleFormat::Ass),
        "vtt" => Some(SubtitleFormat::Vtt),
        _ => None,
    }
}

fn sanitize_file_name(value: &str) -> Option<String> {
    if value.chars().any(char::is_control) {
        return None;
    }
    let clean: String = value
        .chars()
        .filter(|ch| !matches!(ch, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        .take(MAX_FILE_NAME_BYTES)
        .collect();
    (!clean.trim().is_empty()).then_some(clean.trim().to_owned())
}

fn decode_download(response: &HttpResponse) -> Result<Vec<u8>, SubtitleProviderError> {
    match response
        .header("content-encoding")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "identity" | "gzip" => {}
        _ => {
            return Err(SubtitleProviderError::UnsupportedCompression(
                "content-encoding",
            ))
        }
    }
    if response.body.starts_with(&[0x1f, 0x8b]) {
        let mut decoded = Vec::new();
        GzDecoder::new(response.body.as_slice())
            .take(MAX_DOWNLOAD_BYTES + 1)
            .read_to_end(&mut decoded)
            .map_err(|_| SubtitleProviderError::UnsupportedCompression("gzip"))?;
        if decoded.len() as u64 > MAX_DOWNLOAD_BYTES {
            return Err(SubtitleProviderError::BodyTooLarge {
                limit: MAX_DOWNLOAD_BYTES as usize,
            });
        }
        Ok(decoded)
    } else {
        if response.body.starts_with(b"PK\x03\x04") {
            return Err(SubtitleProviderError::UnsupportedCompression("zip"));
        }
        Ok(response.body.clone())
    }
}

fn cache_path(dir: &Path, result: &SubtitleResult, suggested_name: &str) -> PathBuf {
    let safe = sanitize_file_name(suggested_name).unwrap_or_else(|| "subtitle".to_owned());
    let stem = safe
        .rsplit_once('.')
        .map(|(stem, _)| stem)
        .unwrap_or(&safe)
        .chars()
        .take(64)
        .collect::<String>();
    let stem = if stem.trim().is_empty() {
        "subtitle".to_owned()
    } else {
        stem
    };
    dir.join(format!(
        "{}-{}-{}.{}",
        result.file_id,
        result.language,
        stem,
        result.format.extension()
    ))
}

fn write_cached(path: &Path, bytes: &[u8]) -> Result<TextEncoding, SubtitleProviderError> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or(SubtitleProviderError::CacheWrite)?;
    fs::create_dir_all(dir).map_err(|_| SubtitleProviderError::CacheWrite)?;
    let name = format!(
        ".{}-{}-{}.tmp",
        path.file_name()
            .unwrap_or_else(|| OsStr::new("subtitle"))
            .to_string_lossy(),
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    );
    let temp = dir.join(name);
    let outcome = (|| {
        fs::write(&temp, bytes).map_err(|_| SubtitleProviderError::CacheWrite)?;
        // shortcut: only a bounded prefix is validated; stream the whole file
        // through a decoder if trailing binary data ever matters.
        // Binary, oversized and overlong downloads are rejected before caching.
        let decoded = subtitle_search::decode_prefix(&temp)
            .map_err(|_| SubtitleProviderError::InvalidSubtitle)?;
        match fs::rename(&temp, path) {
            Ok(()) => Ok(decoded.encoding),
            Err(_) if path.exists() => {
                // Windows rename may need the old target removed first.
                let _ = fs::remove_file(path);
                fs::rename(&temp, path).map_err(|_| SubtitleProviderError::CacheWrite)?;
                Ok(decoded.encoding)
            }
            Err(_) => Err(SubtitleProviderError::CacheWrite),
        }
    })();
    if outcome.is_err() {
        let _ = fs::remove_file(&temp);
    }
    outcome
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use flate2::{write::GzEncoder, Compression};

    use super::*;

    const SECRET: &str = "os-api-key-that-must-never-leak";
    const USER_AGENT: &str = "NovaPlayer v0.2";
    const SRT: &[u8] = b"1\n00:00:01,000 --> 00:00:02,000\nHello\n";

    #[derive(Clone, Default)]
    struct MockTransport {
        responses: Arc<Mutex<VecDeque<HttpResponse>>>,
        requests: Arc<Mutex<Vec<HttpRequest>>>,
    }

    impl MockTransport {
        fn with(responses: Vec<HttpResponse>) -> Self {
            Self {
                responses: Arc::new(Mutex::new(VecDeque::from(responses))),
                requests: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn requests(&self) -> Vec<HttpRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl SubtitleTransport for MockTransport {
        fn send(&self, request: &HttpRequest) -> Result<HttpResponse, SubtitleProviderError> {
            self.requests.lock().unwrap().push(request.clone());
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .ok_or(SubtitleProviderError::Transport)
        }
    }

    fn response(status: u16, body: impl Into<Vec<u8>>) -> HttpResponse {
        HttpResponse {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    fn json(status: u16, body: &str) -> HttpResponse {
        response(status, body.as_bytes().to_vec())
    }

    fn client(transport: MockTransport) -> SubtitleProviderClient {
        SubtitleProviderClient::with_transport(SECRET, USER_AGENT, transport).unwrap()
    }

    fn query() -> SearchQuery {
        SearchQuery {
            hash: Some(MovieHash {
                hash: 0x2a,
                bytes: 4096,
            }),
            filename: "The Matrix & Friends.mkv".to_owned(),
            language: "English".to_owned(),
            season: Some(2),
            episode: Some(3),
        }
    }

    fn result() -> SubtitleResult {
        SubtitleResult {
            file_id: 42,
            language: "eng".to_owned(),
            format: SubtitleFormat::Srt,
            rating: Some(8.5),
            downloads: 17,
            file_name: "The.Matrix.srt".to_owned(),
            moviehash_match: true,
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            loop {
                let id = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "nova-sub-provider-{label}-{}-{id}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("create temp directory: {error}"),
                }
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn download_json(link: &str, name: &str) -> String {
        format!(r#"{{"link":"{link}","file_name":"{name}","requests":1,"remaining":99}}"#)
    }

    #[test]
    fn search_parses_sanitized_candidates_and_sends_login_free_headers() {
        let transport = MockTransport::with(vec![json(
            200,
            r#"{"data":[{"id":7,"attributes":{"language":"eng","rating":"8.5",
                "download_count":1234,"moviehash_match":true,"files":[
                {"file_id":11,"file_name":"Movie.en.srt"},
                {"file_id":12,"file_name":"../../evil.vtt"}]}}]}"#,
        )]);
        let handle = transport.clone();
        let found = client(transport).search(&query()).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].file_id, 11);
        assert_eq!(found[0].language, "eng");
        assert_eq!(found[0].format, SubtitleFormat::Srt);
        assert_eq!(found[0].rating, Some(8.5));
        assert_eq!(found[0].downloads, 1234);
        assert!(found[0].moviehash_match);
        assert_eq!(found[1].file_name, "....evil.vtt");

        let requests = handle.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, HttpMethod::Get);
        let url = &requests[0].url;
        assert!(url.starts_with("https://api.opensubtitles.com/api/v1/subtitles?"));
        for pair in [
            "episode_number=3",
            "languages=eng",
            "moviebytesize=4096",
            "moviehash=000000000000002a",
            "query=the+matrix+%26+friends.mkv",
            "season_number=2",
        ] {
            assert!(url.contains(pair), "missing {pair}");
        }
        assert!(url.find("episode_number").unwrap() < url.find("season_number").unwrap());
        let headers = &requests[0].headers;
        assert_eq!(headers.get("Api-Key"), Some(SECRET));
        assert_eq!(headers.get("User-Agent"), Some(USER_AGENT));
        assert_eq!(headers.get("Accept"), Some("application/json"));
    }

    #[test]
    fn empty_and_malformed_search_results_are_handled() {
        let empty = client(MockTransport::with(vec![json(200, r#"{"data":[]}"#)]));
        assert!(empty.search(&SearchQuery::default()).unwrap().is_empty());

        let malformed = client(MockTransport::with(vec![json(200, "not json")]));
        assert_eq!(
            malformed.search(&SearchQuery::default()).unwrap_err(),
            SubtitleProviderError::InvalidJson
        );
    }

    #[test]
    fn unauthorized_is_not_retried_and_429_is_bounded() {
        let transport = MockTransport::with(vec![json(401, "")]);
        let handle = transport.clone();
        assert_eq!(
            client(transport)
                .search(&SearchQuery::default())
                .unwrap_err(),
            SubtitleProviderError::Unauthorized
        );
        assert_eq!(handle.requests().len(), 1);

        let limited = MockTransport::with(vec![
            {
                let mut response = json(429, "");
                response.headers.push(("retry-after".into(), "0".into()));
                response
            },
            json(200, r#"{"data":[]}"#),
        ]);
        let handle = limited.clone();
        assert!(client(limited)
            .search(&SearchQuery::default())
            .unwrap()
            .is_empty());
        assert_eq!(handle.requests().len(), 2);
    }

    #[test]
    fn server_errors_stop_after_the_retry_budget() {
        let transport = MockTransport::with(vec![json(500, ""), json(503, ""), json(502, "")]);
        let error = client(transport)
            .search(&SearchQuery::default())
            .unwrap_err();
        assert_eq!(error, SubtitleProviderError::Server { status: 502 });
    }

    #[test]
    fn oversized_bodies_and_foreign_redirects_are_rejected() {
        let transport =
            MockTransport::with(vec![response(200, vec![b' '; MAX_JSON_BYTES as usize + 1])]);
        assert_eq!(
            client(transport)
                .search(&SearchQuery::default())
                .unwrap_err(),
            SubtitleProviderError::BodyTooLarge {
                limit: MAX_JSON_BYTES as usize
            }
        );

        let mut redirect = json(302, "");
        redirect
            .headers
            .push(("location".into(), "https://evil.test/steal".into()));
        let transport = MockTransport::with(vec![redirect]);
        assert_eq!(
            client(transport)
                .search(&SearchQuery::default())
                .unwrap_err(),
            SubtitleProviderError::RedirectBlocked
        );
    }

    #[test]
    fn download_decodes_gzip_and_caches_validated_text() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(SRT).unwrap();
        let gzip = encoder.finish().unwrap();
        let link = "https://www.opensubtitles.com/download/abc/subfile/movie.eng.srt";
        let transport = MockTransport::with(vec![
            json(200, &download_json(link, "../../Movie.en.srt")),
            response(200, gzip),
        ]);
        let handle = transport.clone();
        let temp = TempDir::new("gzip");
        let downloaded = client(transport).download(&result(), &temp.0).unwrap();
        assert!(downloaded.path.starts_with(&temp.0));
        assert_eq!(downloaded.file_id, 42);
        assert_eq!(downloaded.encoding, TextEncoding::Utf8);
        assert_eq!(fs::read(&downloaded.path).unwrap(), SRT);
        assert!(subtitle_search::decode_prefix(&downloaded.path)
            .unwrap()
            .text
            .contains("Hello"));

        let requests = handle.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, HttpMethod::Post);
        assert_eq!(requests[0].headers.get("Api-Key"), Some(SECRET));
        assert_eq!(requests[0].body.as_deref(), Some("{\"file_id\":42}"));
        assert_eq!(requests[1].url, link);
        assert_eq!(requests[1].headers.get("Api-Key"), None);
    }

    #[test]
    fn unsupported_compression_and_foreign_links_are_rejected() {
        let link = "https://www.opensubtitles.com/download/abc/subfile/movie.srt";
        let transport = MockTransport::with(vec![
            json(200, &download_json(link, "movie.srt")),
            response(200, b"PK\x03\x04rest".to_vec()),
        ]);
        let temp = TempDir::new("zip");
        assert_eq!(
            client(transport).download(&result(), &temp.0).unwrap_err(),
            SubtitleProviderError::UnsupportedCompression("zip")
        );

        let mut brotli = response(200, SRT.to_vec());
        brotli
            .headers
            .push(("content-encoding".into(), "br".into()));
        let transport =
            MockTransport::with(vec![json(200, &download_json(link, "movie.srt")), brotli]);
        let temp = TempDir::new("br");
        assert_eq!(
            client(transport).download(&result(), &temp.0).unwrap_err(),
            SubtitleProviderError::UnsupportedCompression("content-encoding")
        );

        let transport = MockTransport::with(vec![json(
            200,
            &download_json("https://evil.test/movie.srt", "movie.srt"),
        )]);
        let temp = TempDir::new("link");
        assert_eq!(
            client(transport).download(&result(), &temp.0).unwrap_err(),
            SubtitleProviderError::InvalidLink
        );
    }

    #[test]
    fn invalid_downloads_leave_no_cache_files() {
        let link = "https://www.opensubtitles.com/download/abc/subfile/movie.srt";
        let transport = MockTransport::with(vec![
            json(200, &download_json(link, "movie.srt")),
            response(200, b"\x00\x01\x02binary".to_vec()),
        ]);
        let temp = TempDir::new("invalid");
        let error = client(transport).download(&result(), &temp.0).unwrap_err();
        assert_eq!(error, SubtitleProviderError::InvalidSubtitle);
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 0);
    }

    #[test]
    fn moviehash_uses_both_ends_of_the_file() {
        let temp = TempDir::new("hash");
        let path = temp.0.join("movie.bin");
        let mut bytes = vec![0_u8; 128 * 1024];
        bytes[..8].copy_from_slice(&5_u64.to_le_bytes());
        bytes[128 * 1024 - 8..].copy_from_slice(&7_u64.to_le_bytes());
        fs::write(&path, &bytes).unwrap();
        let hash = MovieHash::from_file(&path).unwrap();
        assert_eq!(hash.hash, 5 + 7 + (128 * 1024) as u64);
        assert_eq!(hash.bytes, (128 * 1024) as u64);
        assert_eq!(hash.hex(), format!("{:016x}", 5 + 7 + 128 * 1024));

        let small = temp.0.join("small.bin");
        fs::write(&small, b"tiny").unwrap();
        assert_eq!(
            MovieHash::from_file(&small).unwrap_err(),
            SubtitleProviderError::HashRead
        );
    }

    #[test]
    fn secrets_urls_and_bodies_are_never_rendered() {
        assert_eq!(
            SubtitleProviderClient::new("", USER_AGENT).unwrap_err(),
            SubtitleProviderError::InvalidApiKey
        );
        assert_eq!(
            SubtitleProviderClient::new(SECRET, "").unwrap_err(),
            SubtitleProviderError::InvalidUserAgent
        );

        let transport = MockTransport::with(vec![response(401, SECRET.as_bytes().to_vec())]);
        let handle = transport.clone();
        let client = SubtitleProviderClient::with_transport(SECRET, USER_AGENT, transport).unwrap();
        let error = client.search(&query()).unwrap_err();
        let surfaces = [
            format!("{client:?}"),
            format!("{error:?}"),
            error.to_string(),
            format!("{:?}", handle.requests()[0]),
        ];
        for surface in &surfaces {
            assert!(!surface.contains(SECRET), "secret leaked: {surface}");
            assert!(!surface.contains("https://"), "URL leaked: {surface}");
            assert!(
                !surface.contains(USER_AGENT),
                "User-Agent leaked: {surface}"
            );
        }
        assert_eq!(handle.requests()[0].headers.get("Api-Key"), Some(SECRET));
    }
}

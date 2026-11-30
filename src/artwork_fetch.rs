//! Bounded provider-artwork fetching into the filesystem artwork cache.
//!
//! UI-, database- and metadata-free. Requests are accepted only when they carry
//! a URL produced by [`crate::artwork_bridge::ImageUrlPolicy`]; the URL is
//! revalidated here, downloaded without following redirects, and published by
//! [`ArtworkCache::store`], which validates the decoded image and writes
//! atomically.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::artwork::{ArtworkCache, ArtworkKey};

const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_URL_BYTES: usize = 4096;
const MAX_RETRIES: u32 = 1;
const MAX_RETRY_DELAY: Duration = Duration::from_secs(2);
const IMAGE_HOST: &str = "image.tmdb.org";
const IMAGE_PATH_PREFIX: &str = "/t/p/";
const QUEUE_CAPACITY: usize = 4;
const DEFAULT_WORKERS: usize = 2;

/// Failure categories safe to show to users; messages never include the
/// request URL, response body or underlying transport text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtworkFetchErrorKind {
    InvalidUrl,
    Network,
    Status,
    TooLarge,
    BadContentType,
    Decode,
    Cancelled,
    Busy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtworkFetchError {
    pub kind: ArtworkFetchErrorKind,
    pub message: String,
}

impl ArtworkFetchError {
    fn new(kind: ArtworkFetchErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    fn invalid_url() -> Self {
        Self::new(
            ArtworkFetchErrorKind::InvalidUrl,
            "provider artwork URL is not allowed",
        )
    }

    fn cancelled() -> Self {
        Self::new(
            ArtworkFetchErrorKind::Cancelled,
            "artwork fetch was cancelled",
        )
    }

    fn status(status: u16) -> Self {
        Self::new(
            ArtworkFetchErrorKind::Status,
            format!("provider image returned HTTP {status}"),
        )
    }
}

impl fmt::Display for ArtworkFetchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ArtworkFetchError {}

/// A validated provider URL, its cache key, and the caller's byte budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtworkFetchRequest {
    pub url: String,
    pub key: ArtworkKey,
    pub max_bytes: usize,
}

impl ArtworkFetchRequest {
    pub fn new(url: impl Into<String>, key: ArtworkKey, max_bytes: usize) -> Self {
        Self {
            url: url.into(),
            key,
            max_bytes,
        }
    }
}

/// Revalidate policy output before any connection is attempted.
fn validate_url(url: &str) -> Result<&str, ArtworkFetchError> {
    let invalid = ArtworkFetchError::invalid_url();
    if url.len() > MAX_URL_BYTES
        || url
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '@' | '?' | '#' | '\\' | '%' | ' '))
    {
        return Err(invalid);
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(invalid);
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return Err(invalid);
    }
    let Some((authority, path)) = rest.split_once('/') else {
        return Err(invalid);
    };
    if !authority.eq_ignore_ascii_case(IMAGE_HOST) {
        return Err(invalid);
    }
    let path = format!("/{path}");
    let Some(tail) = path.strip_prefix(IMAGE_PATH_PREFIX) else {
        return Err(invalid);
    };
    if tail.is_empty()
        || tail
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(invalid);
    }
    Ok(&url[scheme.len() + 3 + authority.len()..])
}

struct HttpResponse {
    status: u16,
    content_type: Option<String>,
    retry_after: Option<Duration>,
    body: Vec<u8>,
}

fn parse_content_length(headers: &ureq::http::HeaderMap) -> Option<u64> {
    headers
        .get("content-length")?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

/// Injectable HTTP boundary. Production always connects to the one allowed
/// image host; tests point it at a local listener.
trait HttpTransport: Send + Sync {
    fn get(
        &self,
        path: &str,
        max_bytes: usize,
        timeout: Duration,
    ) -> Result<HttpResponse, ArtworkFetchError>;
}

struct UreqTransport {
    agent: ureq::Agent,
    #[cfg(test)]
    endpoint: Option<String>,
}

impl UreqTransport {
    fn new() -> Self {
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .max_response_header_size(MAX_HEADER_BYTES)
            .build()
            .into();
        Self {
            agent,
            #[cfg(test)]
            endpoint: None,
        }
    }

    #[cfg(test)]
    fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }

    fn url(&self, path: &str) -> String {
        #[cfg(test)]
        if let Some(endpoint) = &self.endpoint {
            return format!("{endpoint}{path}");
        }
        format!("https://{IMAGE_HOST}{path}")
    }
}

impl HttpTransport for UreqTransport {
    fn get(
        &self,
        path: &str,
        max_bytes: usize,
        timeout: Duration,
    ) -> Result<HttpResponse, ArtworkFetchError> {
        let response = self
            .agent
            .get(&self.url(path))
            .config()
            .timeout_global(Some(timeout))
            .build()
            .call()
            .map_err(transport_error)?;
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let retry_after = parse_retry_after(response.headers());
        if (200..300).contains(&status)
            && parse_content_length(response.headers()).is_some_and(|len| len > max_bytes as u64)
        {
            return Err(ArtworkFetchError::new(
                ArtworkFetchErrorKind::TooLarge,
                format!("provider image exceeds the {max_bytes}-byte limit"),
            ));
        }
        let body = if (200..300).contains(&status) {
            response
                .into_body()
                .into_with_config()
                .limit(max_bytes as u64)
                .read_to_vec()
                .map_err(transport_error)?
        } else {
            Vec::new()
        };
        Ok(HttpResponse {
            status,
            content_type,
            retry_after,
            body,
        })
    }
}

fn transport_error(error: ureq::Error) -> ArtworkFetchError {
    match error {
        ureq::Error::BodyExceedsLimit(_) => ArtworkFetchError::new(
            ArtworkFetchErrorKind::TooLarge,
            format!("provider image exceeds the {MAX_BODY_BYTES}-byte limit"),
        ),
        ureq::Error::Timeout(_) => ArtworkFetchError::new(
            ArtworkFetchErrorKind::Network,
            "provider image request timed out",
        ),
        ureq::Error::Io(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) =>
        {
            ArtworkFetchError::new(
                ArtworkFetchErrorKind::Network,
                "provider image request timed out",
            )
        }
        _ => ArtworkFetchError::new(
            ArtworkFetchErrorKind::Network,
            "provider image request failed",
        ),
    }
}

fn parse_retry_after(headers: &ureq::http::HeaderMap) -> Option<Duration> {
    let seconds = headers
        .get("retry-after")?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(Duration::from_secs(seconds.min(MAX_RETRY_DELAY.as_secs())))
}

fn is_image_content_type(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        let mime = value.split(';').next().unwrap_or_default().trim();
        mime.as_bytes()
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"image/"))
            && mime.len() > 6
    })
}

fn sleep_before_retry(delay: Duration, deadline: Instant, cancelled: &AtomicBool) {
    let target = Instant::now() + delay.min(deadline.saturating_duration_since(Instant::now()));
    while Instant::now() < target && !cancelled.load(Ordering::Acquire) {
        thread::sleep(
            Duration::from_millis(10).min(target.saturating_duration_since(Instant::now())),
        );
    }
}

/// Synchronous fetcher. Useful directly in tests and as the worker body.
pub struct ArtworkFetcher {
    cache: ArtworkCache,
    transport: Arc<dyn HttpTransport>,
    total_timeout: Duration,
}

impl ArtworkFetcher {
    pub fn new(cache: ArtworkCache) -> Self {
        Self::with_transport(cache, Arc::new(UreqTransport::new()))
    }

    fn with_transport(cache: ArtworkCache, transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            cache,
            transport,
            total_timeout: TOTAL_TIMEOUT,
        }
    }

    pub fn cache(&self) -> &ArtworkCache {
        &self.cache
    }

    /// Return a cached file without requesting anything, otherwise download,
    /// validate and atomically store the image under the request's key.
    pub fn fetch(
        &self,
        request: &ArtworkFetchRequest,
        cancelled: &AtomicBool,
    ) -> Result<PathBuf, ArtworkFetchError> {
        if cancelled.load(Ordering::Acquire) {
            return Err(ArtworkFetchError::cancelled());
        }
        let path = validate_url(&request.url)?;
        if let Some(cached) = self.cache.get(&request.key).map_err(|error| {
            ArtworkFetchError::new(
                ArtworkFetchErrorKind::Decode,
                format!("read artwork cache: {error}"),
            )
        })? {
            return Ok(cached);
        }

        let max_bytes = request.max_bytes.clamp(1, MAX_BODY_BYTES);
        let deadline = Instant::now() + self.total_timeout;
        let mut retries = 0;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ArtworkFetchError::new(
                    ArtworkFetchErrorKind::Network,
                    "provider image request timed out",
                ));
            }
            if cancelled.load(Ordering::Acquire) {
                return Err(ArtworkFetchError::cancelled());
            }
            let response = self.transport.get(path, max_bytes, remaining)?;
            match response.status {
                200..=299 => {
                    if !is_image_content_type(response.content_type.as_deref()) {
                        return Err(ArtworkFetchError::new(
                            ArtworkFetchErrorKind::BadContentType,
                            "provider image was not served as an image",
                        ));
                    }
                    if response.body.len() > max_bytes {
                        return Err(ArtworkFetchError::new(
                            ArtworkFetchErrorKind::TooLarge,
                            format!("provider image exceeds the {max_bytes}-byte limit"),
                        ));
                    }
                    if cancelled.load(Ordering::Acquire) {
                        return Err(ArtworkFetchError::cancelled());
                    }
                    return self
                        .cache
                        .store(&request.key, &response.body)
                        .map_err(|error| {
                            ArtworkFetchError::new(ArtworkFetchErrorKind::Decode, error)
                        });
                }
                429 | 500..=599 if retries < MAX_RETRIES => {
                    let delay = response
                        .retry_after
                        .unwrap_or_else(|| Duration::from_millis(100 * (1_u64 << retries)));
                    sleep_before_retry(delay, deadline, cancelled);
                    retries += 1;
                }
                status => return Err(ArtworkFetchError::status(status)),
            }
        }
    }
}

struct JobInner {
    result: Option<Result<PathBuf, ArtworkFetchError>>,
    waiters: Vec<SyncSender<Result<PathBuf, ArtworkFetchError>>>,
}

struct JobState {
    key: ArtworkKey,
    cancelled: AtomicBool,
    inner: Mutex<JobInner>,
}

impl JobState {
    fn new(key: ArtworkKey) -> Self {
        Self {
            key,
            cancelled: AtomicBool::new(false),
            inner: Mutex::new(JobInner {
                result: None,
                waiters: Vec::new(),
            }),
        }
    }

    fn complete(&self, result: Result<PathBuf, ArtworkFetchError>) {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if inner.result.is_some() {
            return;
        }
        for waiter in inner.waiters.drain(..) {
            let _ = waiter.send(result.clone());
        }
        inner.result = Some(result);
    }

    fn wait(&self) -> Result<PathBuf, ArtworkFetchError> {
        let (sender, receiver) = sync_channel(1);
        {
            let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(result) = &inner.result {
                return result.clone();
            }
            inner.waiters.push(sender);
        }
        receiver
            .recv()
            .unwrap_or_else(|_| Err(ArtworkFetchError::cancelled()))
    }
}

/// Handle for one fetch. Dropping it does not cancel; call `cancel`.
pub struct Ticket {
    state: Option<Arc<JobState>>,
    ready: Option<Result<PathBuf, ArtworkFetchError>>,
}

impl Ticket {
    fn pending(state: Arc<JobState>) -> Self {
        Self {
            state: Some(state),
            ready: None,
        }
    }

    fn ready(result: Result<PathBuf, ArtworkFetchError>) -> Self {
        Self {
            state: None,
            ready: Some(result),
        }
    }

    pub fn is_ready(&self) -> bool {
        self.ready.is_some()
    }

    pub fn cancel(&self) {
        if let Some(state) = &self.state {
            state.cancelled.store(true, Ordering::Release);
        }
    }

    pub fn wait(&self) -> Result<PathBuf, ArtworkFetchError> {
        match (&self.ready, &self.state) {
            (Some(result), _) => result.clone(),
            (None, Some(state)) => state.wait(),
            (None, None) => Err(ArtworkFetchError::cancelled()),
        }
    }
}

struct Job {
    state: Arc<JobState>,
    request: ArtworkFetchRequest,
}

struct Shared {
    fetcher: Arc<ArtworkFetcher>,
    receiver: Mutex<Receiver<Job>>,
    inflight: Mutex<HashMap<ArtworkKey, Arc<JobState>>>,
    shutdown: AtomicBool,
}

/// Bounded worker pool for provider artwork downloads.
pub struct ArtworkFetchService {
    jobs: Option<SyncSender<Job>>,
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
}

impl ArtworkFetchService {
    pub fn new(cache: ArtworkCache) -> Self {
        Self::with_workers(cache, DEFAULT_WORKERS)
    }

    /// Worker count is clamped to at least one so queued jobs always drain.
    pub fn with_workers(cache: ArtworkCache, workers: usize) -> Self {
        let fetcher = Arc::new(ArtworkFetcher::new(cache));
        Self::build(fetcher, workers)
    }

    #[cfg(test)]
    fn with_transport(cache: ArtworkCache, transport: Arc<dyn HttpTransport>) -> Self {
        Self::build(
            Arc::new(ArtworkFetcher::with_transport(cache, transport)),
            1,
        )
    }

    fn build(fetcher: Arc<ArtworkFetcher>, workers: usize) -> Self {
        let (sender, receiver) = sync_channel(QUEUE_CAPACITY);
        let shared = Arc::new(Shared {
            fetcher,
            receiver: Mutex::new(receiver),
            inflight: Mutex::new(HashMap::new()),
            shutdown: AtomicBool::new(false),
        });
        let workers = (0..workers.max(1))
            .filter_map(|index| {
                let shared = shared.clone();
                thread::Builder::new()
                    .name(format!("nova-artwork-fetch-{index}"))
                    .spawn(move || worker(shared))
                    .ok()
            })
            .collect();
        Self {
            jobs: Some(sender),
            shared,
            workers,
        }
    }

    /// Check the cache, deduplicate in-flight keys, then enqueue without
    /// blocking the caller.
    pub fn request(&self, request: ArtworkFetchRequest) -> Result<Ticket, ArtworkFetchError> {
        validate_url(&request.url)?;
        if let Some(cached) = self
            .shared
            .fetcher
            .cache()
            .get(&request.key)
            .map_err(|error| {
                ArtworkFetchError::new(
                    ArtworkFetchErrorKind::Decode,
                    format!("read artwork cache: {error}"),
                )
            })?
        {
            return Ok(Ticket::ready(Ok(cached)));
        }
        if self.shared.shutdown.load(Ordering::Acquire) {
            return Err(ArtworkFetchError::cancelled());
        }
        let mut inflight = self
            .shared
            .inflight
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(state) = inflight.get(&request.key) {
            return Ok(Ticket::pending(state.clone()));
        }
        let state = Arc::new(JobState::new(request.key.clone()));
        let job = Job {
            state: state.clone(),
            request,
        };
        let sender = self
            .jobs
            .as_ref()
            .ok_or_else(ArtworkFetchError::cancelled)?;
        match sender.try_send(job) {
            Ok(()) => {
                inflight.insert(state.key.clone(), state.clone());
                Ok(Ticket::pending(state))
            }
            Err(TrySendError::Full(_)) => Err(ArtworkFetchError::new(
                ArtworkFetchErrorKind::Busy,
                "the artwork queue is full; retry shortly",
            )),
            Err(TrySendError::Disconnected(_)) => Err(ArtworkFetchError::cancelled()),
        }
    }

    /// Cancel pending work and release the workers. Idempotent.
    pub fn shutdown(&self) {
        self.shared.shutdown.store(true, Ordering::Release);
        let mut inflight = self
            .shared
            .inflight
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for state in inflight.values() {
            state.cancelled.store(true, Ordering::Release);
            state.complete(Err(ArtworkFetchError::cancelled()));
        }
        inflight.clear();
    }
}

impl Drop for ArtworkFetchService {
    fn drop(&mut self) {
        self.shutdown();
        // Disconnect the queue so workers waiting in recv can observe shutdown.
        self.jobs.take();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

fn worker(shared: Arc<Shared>) {
    loop {
        let job = {
            let receiver = shared
                .receiver
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            match receiver.recv() {
                Ok(job) => job,
                Err(_) => return,
            }
        };
        let result = if shared.shutdown.load(Ordering::Acquire)
            || job.state.cancelled.load(Ordering::Acquire)
        {
            Err(ArtworkFetchError::cancelled())
        } else {
            shared.fetcher.fetch(&job.request, &job.state.cancelled)
        };
        job.state.complete(result);
        shared
            .inflight
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&job.state.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artwork_bridge::{provider_cache_key, ArtworkRole, ImageUrlPolicy};
    use crate::metadata::tmdb::ImageConfiguration;
    use crate::metadata::{ExternalId, MediaKind, ProviderId};
    use image::codecs::png::PngEncoder;
    use image::{ColorType, ImageEncoder, RgbaImage};
    use std::collections::VecDeque;
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread::JoinHandle;
    use std::time::{SystemTime, UNIX_EPOCH};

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
                "nova-artwork-fetch-{label}-{}-{id}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn png() -> Vec<u8> {
        let image = RgbaImage::from_pixel(4, 4, image::Rgba([10, 20, 30, 255]));
        let mut output = Vec::new();
        PngEncoder::new(&mut output)
            .write_image(image.as_raw(), 4, 4, ColorType::Rgba8.into())
            .unwrap();
        output
    }

    fn policy() -> ImageUrlPolicy {
        ImageUrlPolicy::new(
            "https://image.tmdb.org/t/p/",
            vec!["w500".into(), "w92".into()],
            vec!["w780".into()],
        )
        .unwrap()
    }

    fn key() -> ArtworkKey {
        provider_cache_key(
            &ExternalId::new(ProviderId::Tmdb, MediaKind::Movie, "603"),
            ArtworkRole::Poster,
        )
    }

    fn request(url: &str, max_bytes: usize) -> ArtworkFetchRequest {
        ArtworkFetchRequest::new(url, key(), max_bytes)
    }

    #[derive(Clone)]
    struct MockResponse {
        status: u16,
        body: Vec<u8>,
        headers: Vec<(&'static str, String)>,
        delay: Duration,
        content_length: Option<usize>,
    }

    impl MockResponse {
        fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
            Self {
                status,
                body: body.into(),
                headers: Vec::new(),
                delay: Duration::ZERO,
                content_length: None,
            }
        }

        fn image(body: Vec<u8>) -> Self {
            let mut response = Self::new(200, body);
            response.headers.push(("Content-Type", "image/png".into()));
            response
        }
    }

    struct MockServer {
        base_url: String,
        requests: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        worker: Option<JoinHandle<()>>,
    }

    impl MockServer {
        fn start(responses: Vec<MockResponse>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let responses = Arc::new(Mutex::new(VecDeque::from(responses)));
            let worker_requests = Arc::clone(&requests);
            let worker_stop = Arc::clone(&stop);
            let worker = thread::Builder::new()
                .name("nova-artwork-fetch-test".into())
                .spawn(move || {
                    while !worker_stop.load(Ordering::SeqCst) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                let _ = serve(stream, &responses, &worker_requests);
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(5));
                            }
                            Err(_) => break,
                        }
                    }
                })
                .unwrap();
            Self {
                base_url,
                requests,
                stop,
                worker: Some(worker),
            }
        }

        fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    fn serve(
        mut stream: TcpStream,
        responses: &Mutex<VecDeque<MockResponse>>,
        requests: &Mutex<Vec<String>>,
    ) -> std::io::Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let target = read_target(&mut stream)?;
        requests.lock().unwrap().push(target);
        let response =
            responses.lock().unwrap().pop_front().ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "no response")
            })?;
        thread::sleep(response.delay);
        write!(stream, "HTTP/1.1 {} Mock\r\n", response.status)?;
        for (name, value) in response.headers {
            write!(stream, "{name}: {value}\r\n")?;
        }
        write!(
            stream,
            "Content-Length: {}\r\n",
            response.content_length.unwrap_or(response.body.len())
        )?;
        write!(stream, "Connection: close\r\n\r\n")?;
        stream.write_all(&response.body)?;
        stream.flush()
    }

    fn read_target(stream: &mut TcpStream) -> std::io::Result<String> {
        let mut request = Vec::new();
        let mut chunk = [0_u8; 1024];
        let header_end = loop {
            let count = stream.read(&mut chunk)?;
            if count == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "incomplete request",
                ));
            }
            request.extend_from_slice(&chunk[..count]);
            if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                break index + 4;
            }
            if request.len() > MAX_HEADER_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "request headers too large",
                ));
            }
        };
        let text = String::from_utf8_lossy(&request[..header_end]);
        text.lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .map(str::to_owned)
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "missing request target")
            })
    }

    fn fetcher(server: &MockServer, temp: &TempDir) -> ArtworkFetcher {
        let transport = Arc::new(UreqTransport::new().with_endpoint(server.base_url.clone()));
        ArtworkFetcher::with_transport(ArtworkCache::new(temp.0.join("cache")), transport)
    }

    fn cached_png(fetcher: &ArtworkFetcher) -> bool {
        fetcher.cache().get(&key()).unwrap().is_some()
    }

    #[test]
    fn success_stores_a_valid_png_and_returns_the_cache_file() {
        let server = MockServer::start(vec![MockResponse::image(png())]);
        let temp = TempDir::new("success");
        let fetcher = fetcher(&server, &temp);
        let url = policy().map("/poster.jpg", ArtworkRole::Poster).unwrap();
        let path = fetcher
            .fetch(&request(&url, MAX_BODY_BYTES), &AtomicBool::new(false))
            .unwrap();
        assert!(path.is_file());
        assert!(cached_png(&fetcher));
        assert_eq!(fetcher.cache().get(&key()).unwrap(), Some(path));
        assert_eq!(server.requests(), vec!["/t/p/w500/poster.jpg".to_owned()]);
    }

    #[test]
    fn cache_hit_makes_no_request() {
        let server = MockServer::start(vec![MockResponse::image(png())]);
        let temp = TempDir::new("hit");
        let fetcher = fetcher(&server, &temp);
        let cached = fetcher.cache().store(&key(), &png()).unwrap();
        let url = policy().map("/poster.jpg", ArtworkRole::Poster).unwrap();
        let path = fetcher
            .fetch(&request(&url, MAX_BODY_BYTES), &AtomicBool::new(false))
            .unwrap();
        assert_eq!(path, cached);
        assert!(server.requests().is_empty());
    }

    #[test]
    fn oversized_body_is_rejected() {
        let mut large = MockResponse::image(Vec::new());
        large.content_length = Some(MAX_BODY_BYTES + 1);
        let server = MockServer::start(vec![large]);
        let temp = TempDir::new("large");
        let fetcher = fetcher(&server, &temp);
        let url = policy().map("/poster.jpg", ArtworkRole::Poster).unwrap();
        let error = fetcher
            .fetch(&request(&url, MAX_BODY_BYTES), &AtomicBool::new(false))
            .unwrap_err();
        assert_eq!(error.kind, ArtworkFetchErrorKind::TooLarge, "{error:?}");
        assert_eq!(server.requests().len(), 1);
        assert!(!cached_png(&fetcher));
    }

    #[test]
    fn bad_content_type_and_corrupt_bytes_are_rejected() {
        let mut wrong_type = MockResponse::new(200, png());
        wrong_type
            .headers
            .push(("Content-Type", "text/html".into()));
        let server = MockServer::start(vec![
            wrong_type,
            MockResponse::image(b"not an image".to_vec()),
        ]);
        let temp = TempDir::new("content");
        let fetcher = fetcher(&server, &temp);
        let url = policy().map("/poster.jpg", ArtworkRole::Poster).unwrap();
        let error = fetcher
            .fetch(&request(&url, MAX_BODY_BYTES), &AtomicBool::new(false))
            .unwrap_err();
        assert_eq!(error.kind, ArtworkFetchErrorKind::BadContentType);
        let error = fetcher
            .fetch(&request(&url, MAX_BODY_BYTES), &AtomicBool::new(false))
            .unwrap_err();
        assert_eq!(error.kind, ArtworkFetchErrorKind::Decode, "{error:?}");
        assert_eq!(server.requests().len(), 2);
        assert!(!cached_png(&fetcher));
    }

    #[test]
    fn client_error_is_not_retried_while_429_and_5xx_get_one_retry() {
        let mut limited = MockResponse::new(429, Vec::new());
        limited.headers.push(("Retry-After", "0".into()));
        let server = MockServer::start(vec![
            MockResponse::new(404, Vec::new()),
            limited,
            MockResponse::image(png()),
            MockResponse::new(500, Vec::new()),
            MockResponse::new(502, Vec::new()),
            MockResponse::new(503, Vec::new()),
        ]);
        let temp = TempDir::new("status");
        let fetcher = fetcher(&server, &temp);
        let url = policy().map("/poster.jpg", ArtworkRole::Poster).unwrap();
        let error = fetcher
            .fetch(&request(&url, MAX_BODY_BYTES), &AtomicBool::new(false))
            .unwrap_err();
        assert_eq!(error.kind, ArtworkFetchErrorKind::Status);
        assert!(error.message.contains("404"));
        assert_eq!(server.requests().len(), 1);
        assert!(!cached_png(&fetcher));

        let path = fetcher
            .fetch(&request(&url, MAX_BODY_BYTES), &AtomicBool::new(false))
            .unwrap();
        assert!(path.is_file());
        assert_eq!(server.requests().len(), 3);

        let other = ArtworkFetchRequest::new(
            "https://image.tmdb.org/t/p/w500/other.jpg",
            ArtworkKey::provider("tmdb", "604", "poster"),
            MAX_BODY_BYTES,
        );
        let error = fetcher.fetch(&other, &AtomicBool::new(false)).unwrap_err();
        assert_eq!(error.kind, ArtworkFetchErrorKind::Status);
        assert!(error.message.contains("502"));
        assert_eq!(server.requests().len(), 5);
    }

    #[test]
    fn redirects_foreign_hosts_and_userinfo_are_rejected() {
        let mut redirect = MockResponse::new(302, Vec::new());
        redirect
            .headers
            .push(("Location", "http://127.0.0.1:1/redirected".into()));
        let server = MockServer::start(vec![redirect]);
        let temp = TempDir::new("reject");
        let fetcher = fetcher(&server, &temp);
        let error = fetcher
            .fetch(
                &request(&server.base_url.clone(), MAX_BODY_BYTES),
                &AtomicBool::new(false),
            )
            .unwrap_err();
        assert_eq!(error.kind, ArtworkFetchErrorKind::InvalidUrl);
        assert_eq!(server.requests().len(), 0);

        for url in [
            "https://evil.example/t/p/w500/poster.jpg",
            "http://image.tmdb.org/t/p/w500/poster.jpg",
            "https://user@image.tmdb.org/t/p/w500/poster.jpg",
            "https://image.tmdb.org/evil/poster.jpg",
            "https://image.tmdb.org/t/p/../poster.jpg",
        ] {
            let error = fetcher
                .fetch(&request(url, MAX_BODY_BYTES), &AtomicBool::new(false))
                .unwrap_err();
            assert_eq!(error.kind, ArtworkFetchErrorKind::InvalidUrl, "{url}");
        }

        let error = fetcher
            .fetch(
                &request("https://image.tmdb.org/t/p/w500/poster.jpg", MAX_BODY_BYTES),
                &AtomicBool::new(false),
            )
            .unwrap_err();
        assert_eq!(error.kind, ArtworkFetchErrorKind::Status);
        assert_eq!(server.requests().len(), 1);
        assert!(!cached_png(&fetcher));
    }

    #[test]
    fn service_dedupes_inflight_keys_and_returns_cached_files() {
        let mut slow = MockResponse::image(png());
        slow.delay = Duration::from_millis(200);
        let server = MockServer::start(vec![slow]);
        let temp = TempDir::new("dedupe");
        let transport = Arc::new(UreqTransport::new().with_endpoint(server.base_url.clone()));
        let service =
            ArtworkFetchService::with_transport(ArtworkCache::new(temp.0.join("cache")), transport);
        let url = policy().map("/poster.jpg", ArtworkRole::Poster).unwrap();
        let first = service.request(request(&url, MAX_BODY_BYTES)).unwrap();
        let second = service.request(request(&url, MAX_BODY_BYTES)).unwrap();
        let path = first.wait().unwrap();
        assert_eq!(second.wait().unwrap(), path);
        assert!(path.is_file());
        assert_eq!(server.requests().len(), 1);
        assert_eq!(
            service
                .request(request(&url, MAX_BODY_BYTES))
                .unwrap()
                .wait()
                .unwrap(),
            path
        );
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn cancel_and_shutdown_complete_waiters_without_storing() {
        let mut slow = MockResponse::image(png());
        slow.delay = Duration::from_millis(300);
        let server = MockServer::start(vec![slow.clone(), slow]);
        let temp = TempDir::new("cancel");
        let transport = Arc::new(UreqTransport::new().with_endpoint(server.base_url.clone()));
        let service =
            ArtworkFetchService::with_transport(ArtworkCache::new(temp.0.join("cache")), transport);
        let url = policy().map("/poster.jpg", ArtworkRole::Poster).unwrap();
        let ticket = service.request(request(&url, MAX_BODY_BYTES)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while server.requests().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        ticket.cancel();
        let error = ticket.wait().unwrap_err();
        assert_eq!(error.kind, ArtworkFetchErrorKind::Cancelled);

        let ticket = service.request(request(&url, MAX_BODY_BYTES)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while server.requests().len() < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        service.shutdown();
        let error = ticket.wait().unwrap_err();
        assert_eq!(error.kind, ArtworkFetchErrorKind::Cancelled);
        assert!(service
            .request(request(&url, MAX_BODY_BYTES))
            .is_err_and(|error| error.kind == ArtworkFetchErrorKind::Cancelled));
        assert!(!path_exists(&temp));
    }

    fn path_exists(temp: &TempDir) -> bool {
        let root = temp.0.join("cache");
        fs::read_dir(root).is_ok_and(|mut entries| entries.next().is_some())
    }

    #[test]
    fn url_validation_is_strict() {
        assert!(validate_url("https://image.tmdb.org/t/p/w500/poster.jpg").is_ok());
        for url in [
            "https://IMAGE.TMDB.ORG/t/p/w500/poster.jpg",
            "https://image.tmdb.org/t/p/w500/a/poster.jpg",
        ] {
            assert!(validate_url(url).is_ok(), "{url}");
        }
        for url in [
            "",
            "image.tmdb.org/t/p/w500/poster.jpg",
            "https://image.tmdb.org",
            "https://image.tmdb.org/t/p",
            "https://image.tmdb.org/t/p/",
            "https://image.tmdb.org/t/p//poster.jpg",
            "https://image.tmdb.org/t/p/w500/../poster.jpg",
            "https://image.tmdb.org:443/t/p/w500/poster.jpg",
            "https://user@image.tmdb.org/t/p/w500/poster.jpg",
            "https://image.tmdb.org/t/p/w500/poster.jpg?q=1",
            "https://image.tmdb.org/t/p/w500/poster.jpg#x",
            "http://image.tmdb.org/t/p/w500/poster.jpg",
        ] {
            assert!(validate_url(url).is_err(), "{url}");
        }
        let configuration = ImageConfiguration {
            base_url: "http://image.tmdb.org/t/p/".into(),
            secure_base_url: "https://image.tmdb.org/t/p/".into(),
            poster_sizes: vec!["w500".into()],
            backdrop_sizes: vec!["w780".into()],
        };
        let mapped = ImageUrlPolicy::from_tmdb(&configuration)
            .unwrap()
            .map("/poster.jpg", ArtworkRole::Poster)
            .unwrap();
        assert_eq!(validate_url(&mapped).unwrap(), "/t/p/w500/poster.jpg");
    }
}

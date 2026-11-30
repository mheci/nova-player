//! Blocking TMDB v3 HTTP transport.
//!
//! Calls hold the API key in memory and must run off the UI thread. Errors never
//! include the key, request URL, response body, or underlying transport messages.

use std::fmt;
use std::thread;
use std::time::{Duration, Instant};

use ureq::http::HeaderMap;

use super::tmdb::{
    parse_configuration, parse_movie_details, parse_movie_search, parse_tv_details, parse_tv_search,
};
use super::tmdb::{Configuration, MovieDetails, MovieSearchResponse, TvDetails, TvSearchResponse};

const API_ORIGIN: &str = "https://api.themoviedb.org";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BODY_BYTES: u64 = 2 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_URL_BYTES: usize = 4096;
const MAX_API_KEY_BYTES: usize = 256;
const MAX_LANGUAGE_BYTES: usize = 64;
const MAX_TITLE_BYTES: usize = 1024;
const MAX_PAGE: u32 = 500;
const MAX_RETRIES: u32 = 2;
const MAX_RETRY_DELAY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TmdbError {
    InvalidApiKey,
    InvalidLanguage,
    InvalidTitle,
    InvalidPage,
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

impl fmt::Display for TmdbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidApiKey => f.write_str("invalid TMDB API key"),
            Self::InvalidLanguage => f.write_str("invalid TMDB language"),
            Self::InvalidTitle => f.write_str("invalid TMDB search title"),
            Self::InvalidPage => f.write_str("TMDB page must be between 1 and 500"),
            Self::InvalidId => f.write_str("TMDB ID must be greater than zero"),
            Self::UrlTooLong { limit } => {
                write!(f, "TMDB request URL exceeds the {limit}-byte limit")
            }
            Self::Unauthorized => f.write_str("TMDB rejected the API key"),
            Self::NotFound => f.write_str("TMDB resource was not found"),
            Self::RateLimited { .. } => f.write_str("TMDB rate limit exceeded"),
            Self::Server { status } => write!(f, "TMDB server returned HTTP {status}"),
            Self::RedirectBlocked => f.write_str("TMDB redirects are blocked"),
            Self::UnexpectedStatus { status } => write!(f, "TMDB returned HTTP {status}"),
            Self::Timeout => f.write_str("TMDB request timed out"),
            Self::Transport => f.write_str("TMDB transport failed"),
            Self::BodyTooLarge { limit } => {
                write!(f, "TMDB response body exceeds the {limit}-byte limit")
            }
            Self::InvalidJson => f.write_str("TMDB returned malformed JSON"),
        }
    }
}

impl std::error::Error for TmdbError {}

/// A reusable blocking client. Production requests always use TMDB's HTTPS origin.
pub struct TmdbClient {
    base_url: String,
    api_key: String,
    language: String,
    total_timeout: Duration,
    agent: ureq::Agent,
}

impl fmt::Debug for TmdbClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TmdbClient")
            .field("api_key", &"[redacted]")
            .finish_non_exhaustive()
    }
}

impl TmdbClient {
    pub fn new(api_key: impl Into<String>, language: impl Into<String>) -> Result<Self, TmdbError> {
        Self::build(
            API_ORIGIN.to_owned(),
            api_key.into(),
            language.into(),
            TOTAL_TIMEOUT,
        )
    }

    fn build(
        base_url: String,
        api_key: String,
        language: String,
        total_timeout: Duration,
    ) -> Result<Self, TmdbError> {
        validate_text(&api_key, MAX_API_KEY_BYTES).ok_or(TmdbError::InvalidApiKey)?;
        validate_text(&language, MAX_LANGUAGE_BYTES).ok_or(TmdbError::InvalidLanguage)?;
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .max_response_header_size(MAX_HEADER_BYTES)
            .build()
            .into();
        Ok(Self {
            base_url,
            api_key,
            language,
            total_timeout,
            agent,
        })
    }

    pub fn search_movie(
        &self,
        title: &str,
        year: Option<i32>,
        page: u32,
    ) -> Result<MovieSearchResponse, TmdbError> {
        let query = search_query(title, year, page, "year")?;
        self.get_json("/3/search/movie", &query, parse_movie_search)
    }

    pub fn search_tv(
        &self,
        title: &str,
        first_air_date_year: Option<i32>,
        page: u32,
    ) -> Result<TvSearchResponse, TmdbError> {
        let query = search_query(title, first_air_date_year, page, "first_air_date_year")?;
        self.get_json("/3/search/tv", &query, parse_tv_search)
    }

    pub fn movie_details(&self, id: u64) -> Result<MovieDetails, TmdbError> {
        if id == 0 {
            return Err(TmdbError::InvalidId);
        }
        self.get_json(&format!("/3/movie/{id}"), &[], parse_movie_details)
    }

    pub fn tv_details(&self, id: u64) -> Result<TvDetails, TmdbError> {
        if id == 0 {
            return Err(TmdbError::InvalidId);
        }
        self.get_json(&format!("/3/tv/{id}"), &[], parse_tv_details)
    }

    pub fn configuration(&self) -> Result<Configuration, TmdbError> {
        self.get_json("/3/configuration", &[], parse_configuration)
    }

    fn get_json<T>(
        &self,
        path: &str,
        query: &[(&str, String)],
        parse: fn(&str) -> Result<T, serde_json::Error>,
    ) -> Result<T, TmdbError> {
        check_url_length(&self.base_url, path, &self.api_key, &self.language, query)?;
        let url = format!("{}{path}", self.base_url);
        let deadline = Instant::now() + self.total_timeout;
        let mut retries = 0;

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(TmdbError::Timeout);
            }
            let response = self
                .agent
                .get(&url)
                .query("api_key", &self.api_key)
                .query("language", &self.language)
                .query_pairs(query.iter().map(|(name, value)| (*name, value.as_str())))
                .config()
                .timeout_global(Some(remaining))
                .build()
                .call()
                .map_err(transport_error)?;
            let status = response.status().as_u16();
            let retry_after = parse_retry_after(response.headers());

            match status {
                200..=299 => {
                    let body = response
                        .into_body()
                        .into_with_config()
                        .limit(MAX_BODY_BYTES)
                        .read_to_string()
                        .map_err(transport_error)?;
                    return parse(&body).map_err(|_| TmdbError::InvalidJson);
                }
                401 => return Err(TmdbError::Unauthorized),
                404 => return Err(TmdbError::NotFound),
                429 if retries < MAX_RETRIES => {
                    sleep_before_retry(retry_delay(retries, retry_after), deadline);
                    retries += 1;
                }
                429 => {
                    return Err(TmdbError::RateLimited { retry_after });
                }
                500..=599 if retries < MAX_RETRIES => {
                    sleep_before_retry(retry_delay(retries, None), deadline);
                    retries += 1;
                }
                500..=599 => return Err(TmdbError::Server { status }),
                300..=399 => return Err(TmdbError::RedirectBlocked),
                _ => return Err(TmdbError::UnexpectedStatus { status }),
            }
        }
    }
}

fn validate_text(value: &str, max_bytes: usize) -> Option<()> {
    (!value.trim().is_empty() && value.len() <= max_bytes && !value.chars().any(char::is_control))
        .then_some(())
}

fn search_query(
    title: &str,
    year: Option<i32>,
    page: u32,
    year_parameter: &'static str,
) -> Result<Vec<(&'static str, String)>, TmdbError> {
    validate_text(title, MAX_TITLE_BYTES).ok_or(TmdbError::InvalidTitle)?;
    if !(1..=MAX_PAGE).contains(&page) {
        return Err(TmdbError::InvalidPage);
    }
    let mut query = vec![
        ("query", title.to_owned()),
        ("page", page.to_string()),
        ("include_adult", "false".to_owned()),
    ];
    if let Some(year) = year {
        query.push((year_parameter, year.to_string()));
    }
    Ok(query)
}

fn check_url_length(
    base_url: &str,
    path: &str,
    api_key: &str,
    language: &str,
    query: &[(&str, String)],
) -> Result<(), TmdbError> {
    let encoded_len = |name: &str, value: &str| name.len() + 1 + value.len() * 3 + 1;
    let max_length = base_url.len()
        + path.len()
        + 1
        + encoded_len("api_key", api_key)
        + encoded_len("language", language)
        + query
            .iter()
            .map(|(name, value)| encoded_len(name, value))
            .sum::<usize>();
    if max_length > MAX_URL_BYTES {
        Err(TmdbError::UrlTooLong {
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

fn retry_delay(attempt: u32, retry_after: Option<Duration>) -> Duration {
    retry_after
        .unwrap_or(Duration::from_millis(100 * (1_u64 << attempt)))
        .min(MAX_RETRY_DELAY)
}

fn sleep_before_retry(delay: Duration, deadline: Instant) {
    thread::sleep(delay.min(deadline.saturating_duration_since(Instant::now())));
}

fn transport_error(error: ureq::Error) -> TmdbError {
    match error {
        ureq::Error::Timeout(_) => TmdbError::Timeout,
        ureq::Error::BodyExceedsLimit(_) => TmdbError::BodyTooLarge {
            limit: MAX_BODY_BYTES as usize,
        },
        ureq::Error::Io(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) =>
        {
            TmdbError::Timeout
        }
        _ => TmdbError::Transport,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    use super::*;

    const API_KEY: &str = "tmdb-test-secret-that-must-never-leak";
    const LANGUAGE: &str = "en-US";

    struct MockResponse {
        status: u16,
        body: Vec<u8>,
        headers: Vec<(&'static str, String)>,
        delay: Duration,
    }

    impl MockResponse {
        fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
            Self {
                status,
                body: body.into(),
                headers: Vec::new(),
                delay: Duration::ZERO,
            }
        }

        fn json(body: &str) -> Self {
            Self::new(200, body.as_bytes().to_vec())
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
                .name("tmdb-http-test".into())
                .spawn(move || {
                    while !worker_stop.load(Ordering::SeqCst) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                let _ = serve_request(stream, &responses, &worker_requests);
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

    /// Accepts one connection, counts it, signals the test, then deliberately
    /// never completes the response. Counting on accept (rather than after
    /// reading the request) keeps the observation if the client times out and
    /// closes before the worker is scheduled.
    struct StalledServer {
        base_url: String,
        requests: Arc<Mutex<Vec<String>>>,
        accepted: mpsc::Receiver<()>,
        stop: Arc<AtomicBool>,
        worker: Option<JoinHandle<()>>,
    }

    impl StalledServer {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let (accepted_tx, accepted_rx) = mpsc::channel();
            let worker_requests = Arc::clone(&requests);
            let worker_stop = Arc::clone(&stop);
            let worker = thread::Builder::new()
                .name("tmdb-http-stall-test".into())
                .spawn(move || {
                    while !worker_stop.load(Ordering::SeqCst) {
                        match listener.accept() {
                            Ok((_stream, _)) => {
                                worker_requests.lock().unwrap().push("accepted".to_owned());
                                let _ = accepted_tx.send(());
                                // Hold the connection open without writing a response.
                                while !worker_stop.load(Ordering::SeqCst) {
                                    thread::sleep(Duration::from_millis(5));
                                }
                                break;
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
                accepted: accepted_rx,
                stop,
                worker: Some(worker),
            }
        }

        fn wait_until_accepted(&self) {
            self.accepted
                .recv_timeout(Duration::from_secs(2))
                .expect("mock server never accepted the request");
        }

        fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for StalledServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    fn serve_request(
        mut stream: TcpStream,
        responses: &Mutex<VecDeque<MockResponse>>,
        requests: &Mutex<Vec<String>>,
    ) -> std::io::Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        let target = read_request_target(&mut stream)?;
        requests.lock().unwrap().push(target);
        let response =
            responses.lock().unwrap().pop_front().ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "no response")
            })?;
        thread::sleep(response.delay);
        write!(stream, "HTTP/1.1 {} Mock\r\n", response.status)?;
        write!(stream, "Content-Type: application/json\r\n")?;
        write!(stream, "Content-Length: {}\r\n", response.body.len())?;
        write!(stream, "Connection: close\r\n")?;
        for (name, value) in response.headers {
            write!(stream, "{name}: {value}\r\n")?;
        }
        write!(stream, "\r\n")?;
        stream.write_all(&response.body)?;
        stream.flush()
    }

    fn read_request_target(stream: &mut TcpStream) -> std::io::Result<String> {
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
        let request_line = text.lines().next().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "missing request line")
        })?;
        request_line
            .split_whitespace()
            .nth(1)
            .map(str::to_owned)
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "missing request target")
            })
    }

    fn test_client(base_url: &str) -> TmdbClient {
        TmdbClient::build(
            base_url.to_owned(),
            API_KEY.to_owned(),
            LANGUAGE.to_owned(),
            Duration::from_secs(2),
        )
        .unwrap()
    }

    fn assert_redacted<T: fmt::Debug>(value: &T, secret: &str) {
        assert!(
            !format!("{value:?}").contains(secret),
            "secret leaked through Debug"
        );
    }

    fn assert_error_redacted(error: &TmdbError, secret: &str) {
        assert_redacted(error, secret);
        assert!(
            !error.to_string().contains(secret),
            "secret leaked through Display"
        );
    }

    fn assert_request(target: &str, path: &str, parameters: &[(&str, &str)]) {
        assert!(
            target.starts_with(&format!("{path}?")),
            "unexpected request path"
        );
        assert_eq!(target.matches("api_key=").count(), 1);
        assert_eq!(target.matches("language=").count(), 1);
        for (name, value) in parameters {
            assert!(
                target.contains(&format!("{name}={value}")),
                "request omitted or misencoded {name}"
            );
        }
    }

    #[test]
    fn searches_details_and_configuration_use_v3_paths_and_encoded_parameters() {
        let server = MockServer::start(vec![
            MockResponse::json(
                r#"{"page":1,"results":[{"id":603,"title":"The Matrix","release_date":"1999-03-31"}],"total_pages":1,"total_results":1}"#,
            ),
            MockResponse::json(
                r#"{"page":2,"results":[{"id":1396,"name":"Breaking Bad","first_air_date":"2008-01-20"}],"total_pages":2,"total_results":1}"#,
            ),
            MockResponse::json(r#"{"id":603,"title":"The Matrix","genres":[]}"#),
            MockResponse::json(r#"{"id":1396,"name":"Breaking Bad","genres":[]}"#),
            MockResponse::json(
                r#"{"images":{"base_url":"http://image.tmdb.org/t/p/","secure_base_url":"https://image.tmdb.org/t/p/"}}"#,
            ),
        ]);
        let client = test_client(&server.base_url);
        assert_redacted(&client, API_KEY);

        let movies = client
            .search_movie("The Matrix & Friends", Some(1999), 1)
            .unwrap();
        assert_eq!(movies.results[0].id, 603);
        let shows = client.search_tv("Breaking Bad", Some(2008), 2).unwrap();
        assert_eq!(shows.results[0].id, 1396);
        assert_eq!(client.movie_details(603).unwrap().id, 603);
        assert_eq!(client.tv_details(1396).unwrap().id, 1396);
        assert_eq!(
            client.configuration().unwrap().images.secure_base_url,
            "https://image.tmdb.org/t/p/"
        );

        let requests = server.requests();
        assert_eq!(requests.len(), 5);
        assert_request(
            &requests[0],
            "/3/search/movie",
            &[
                ("api_key", API_KEY),
                ("language", LANGUAGE),
                ("query", "The%20Matrix%20%26%20Friends"),
                ("page", "1"),
                ("year", "1999"),
            ],
        );
        assert_request(
            &requests[1],
            "/3/search/tv",
            &[
                ("api_key", API_KEY),
                ("language", LANGUAGE),
                ("query", "Breaking%20Bad"),
                ("page", "2"),
                ("first_air_date_year", "2008"),
            ],
        );
        for (target, path) in
            requests[2..]
                .iter()
                .zip(["/3/movie/603", "/3/tv/1396", "/3/configuration"])
        {
            assert_request(
                target,
                path,
                &[("api_key", API_KEY), ("language", LANGUAGE)],
            );
        }
    }

    #[test]
    fn malformed_json_returns_a_redacted_typed_error() {
        let server = MockServer::start(vec![MockResponse::json("not json")]);
        let error = test_client(&server.base_url).configuration().unwrap_err();
        assert_eq!(error, TmdbError::InvalidJson);
        assert_error_redacted(&error, API_KEY);
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn oversized_body_is_rejected() {
        let server = MockServer::start(vec![MockResponse::new(
            200,
            vec![b' '; MAX_BODY_BYTES as usize + 1],
        )]);
        let error = test_client(&server.base_url).configuration().unwrap_err();
        assert_eq!(
            error,
            TmdbError::BodyTooLarge {
                limit: MAX_BODY_BYTES as usize
            }
        );
        assert_error_redacted(&error, API_KEY);
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn unauthorized_response_is_not_retried() {
        let server = MockServer::start(vec![MockResponse::new(401, b"denied".to_vec())]);
        let error = test_client(&server.base_url).configuration().unwrap_err();
        assert_eq!(error, TmdbError::Unauthorized);
        assert_error_redacted(&error, API_KEY);
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn missing_resource_is_not_retried() {
        let server = MockServer::start(vec![MockResponse::new(404, Vec::new())]);
        let error = test_client(&server.base_url)
            .movie_details(603)
            .unwrap_err();
        assert_eq!(error, TmdbError::NotFound);
        assert_error_redacted(&error, API_KEY);
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn rate_limit_is_retried_with_bounded_backoff() {
        let server = MockServer::start(vec![
            MockResponse::new(429, b"slow down".to_vec()),
            MockResponse::json(
                r#"{"images":{"base_url":"http://image.tmdb.org/t/p/","secure_base_url":"https://image.tmdb.org/t/p/"}}"#,
            ),
        ]);
        let configuration = test_client(&server.base_url).configuration().unwrap();
        assert!(configuration.images.poster_sizes.is_empty());
        assert_eq!(server.requests().len(), 2);
    }

    #[test]
    fn server_errors_stop_after_the_retry_limit() {
        let server = MockServer::start(vec![
            MockResponse::new(500, Vec::new()),
            MockResponse::new(502, Vec::new()),
            MockResponse::new(503, Vec::new()),
        ]);
        let error = test_client(&server.base_url).configuration().unwrap_err();
        assert_eq!(error, TmdbError::Server { status: 503 });
        assert_error_redacted(&error, API_KEY);
        assert_eq!(server.requests().len(), 3);
    }

    #[test]
    fn slow_response_returns_timeout() {
        // The body the mock server deliberately never sends; it must not leak.
        const SECRET_BODY: &str = "secret-response-body-must-never-leak";
        let server = StalledServer::start();
        let client = TmdbClient::build(
            server.base_url.clone(),
            API_KEY.to_owned(),
            LANGUAGE.to_owned(),
            Duration::from_millis(75),
        )
        .unwrap();
        let started = Instant::now();
        let error = client.configuration().unwrap_err();
        assert_eq!(error, TmdbError::Timeout);
        assert!(started.elapsed() < Duration::from_secs(2));

        // The server signals only after it has accepted and counted the
        // connection, so the assertion cannot race the client's short timeout.
        server.wait_until_accepted();
        assert_eq!(server.requests().len(), 1);

        assert_error_redacted(&error, API_KEY);
        assert!(!format!("{error:?}").contains(&server.base_url));
        assert!(!error.to_string().contains(&server.base_url));
        assert!(!format!("{error:?}").contains(SECRET_BODY));
        assert!(!error.to_string().contains(SECRET_BODY));
    }

    #[test]
    fn redirects_are_not_followed() {
        let mut response = MockResponse::new(302, Vec::new());
        response
            .headers
            .push(("Location", "http://127.0.0.1:1/redirected".into()));
        let server = MockServer::start(vec![response]);
        let error = test_client(&server.base_url).configuration().unwrap_err();
        assert_eq!(error, TmdbError::RedirectBlocked);
        assert_error_redacted(&error, API_KEY);
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn invalid_inputs_fail_before_any_request() {
        let production = TmdbClient::new(API_KEY, LANGUAGE).unwrap();
        assert_eq!(production.base_url, API_ORIGIN);
        assert_redacted(&production, API_KEY);

        assert_eq!(
            TmdbClient::new(String::new(), LANGUAGE).unwrap_err(),
            TmdbError::InvalidApiKey
        );
        assert_eq!(
            TmdbClient::new(API_KEY, String::new()).unwrap_err(),
            TmdbError::InvalidLanguage
        );

        let client = test_client("http://127.0.0.1:1");
        for (error, expected) in [
            (
                client.search_movie("", None, 1).unwrap_err(),
                TmdbError::InvalidTitle,
            ),
            (
                client.search_movie("Title", None, 0).unwrap_err(),
                TmdbError::InvalidPage,
            ),
            (
                client
                    .search_movie("Title", None, MAX_PAGE + 1)
                    .unwrap_err(),
                TmdbError::InvalidPage,
            ),
            (client.movie_details(0).unwrap_err(), TmdbError::InvalidId),
            (client.tv_details(0).unwrap_err(), TmdbError::InvalidId),
        ] {
            assert_eq!(error, expected);
            assert_error_redacted(&error, API_KEY);
        }
    }

    #[test]
    fn worst_case_encoded_url_is_bounded_before_connecting() {
        let api_key = "k".repeat(MAX_API_KEY_BYTES);
        let language = "l".repeat(MAX_LANGUAGE_BYTES);
        let title = "t".repeat(MAX_TITLE_BYTES);
        let client = TmdbClient::build(
            "http://127.0.0.1:1".into(),
            api_key.clone(),
            language,
            TOTAL_TIMEOUT,
        )
        .unwrap();
        let error = client
            .search_movie(&title, Some(2024), MAX_PAGE)
            .unwrap_err();
        assert_eq!(
            error,
            TmdbError::UrlTooLong {
                limit: MAX_URL_BYTES
            }
        );
        assert_error_redacted(&error, &api_key);
    }
}

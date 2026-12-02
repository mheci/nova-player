//! Blocking GitHub releases transport for update checks.
//!
//! Public API only: no token, no proxy, no redirects, no downloads and no
//! execution. Errors never contain the request URL, response body or headers.

use std::fmt;
use std::thread;
use std::time::{Duration, Instant};

use ureq::http::HeaderMap;

use crate::update_check::{
    self, CheckPolicy, CheckResult, HttpGet, HttpResponse, ReleasePreference, Target, UpdateError,
    UpdatePlan, Version,
};

const API_ORIGIN: &str = "https://api.github.com";
const LATEST_PATH: &str = "/repos/mheci/nova-player/releases/latest";
const RELEASES_QUERY: &str = "/repos/mheci/nova-player/releases?per_page=10";
const USER_AGENT: &str = concat!("nova-player/", env!("CARGO_PKG_VERSION"));
const ACCEPT: &str = "application/vnd.github+json";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BODY_BYTES: u64 = 512 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_RETRIES: u32 = 2;
const MAX_RETRY_DELAY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
enum TransportError {
    NotFound,
    RateLimited,
    RedirectBlocked,
    Server { status: u16 },
    UnexpectedStatus { status: u16 },
    Timeout,
    Transport,
    BodyTooLarge { limit: usize },
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("GitHub release endpoint was not found"),
            Self::RateLimited => f.write_str("GitHub rate limit exceeded"),
            Self::RedirectBlocked => f.write_str("GitHub redirects are blocked"),
            Self::Server { status } => write!(f, "GitHub returned HTTP {status}"),
            Self::UnexpectedStatus { status } => write!(f, "GitHub returned HTTP {status}"),
            Self::Timeout => f.write_str("GitHub request timed out"),
            Self::Transport => f.write_str("GitHub request failed"),
            Self::BodyTooLarge { limit } => {
                write!(f, "GitHub response exceeds the {limit}-byte limit")
            }
        }
    }
}

struct GithubClient {
    base_url: String,
    agent: ureq::Agent,
    total_timeout: Duration,
}

impl GithubClient {
    fn new() -> Self {
        Self::build(API_ORIGIN, TOTAL_TIMEOUT)
    }

    fn build(base_url: &str, total_timeout: Duration) -> Self {
        let agent = ureq::Agent::config_builder()
            .proxy(None) // ignore proxy environment variables
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .max_response_header_size(MAX_HEADER_BYTES)
            .build()
            .into();
        Self {
            base_url: base_url.to_owned(),
            agent,
            total_timeout,
        }
    }

    fn releases_url(&self, preference: ReleasePreference) -> String {
        let path = match preference {
            ReleasePreference::StableOnly => LATEST_PATH,
            _ => RELEASES_QUERY,
        };
        format!("{}{path}", self.base_url)
    }

    fn allowed_url(&self, url: &str) -> bool {
        url.strip_prefix(&self.base_url)
            .is_some_and(|path| path == LATEST_PATH || path == RELEASES_QUERY)
    }

    fn fetch(&self, url: &str) -> Result<HttpResponse, TransportError> {
        if !self.allowed_url(url) {
            return Err(TransportError::Transport);
        }
        let deadline = Instant::now() + self.total_timeout;
        let mut retries = 0;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(TransportError::Timeout);
            }
            let response = self
                .agent
                .get(url)
                .header("User-Agent", USER_AGENT)
                .header("Accept", ACCEPT)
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
                        .read_to_vec()
                        .map_err(transport_error)?;
                    return Ok(HttpResponse { status, body });
                }
                404 => return Err(TransportError::NotFound),
                403 | 429 if retries < MAX_RETRIES => {
                    sleep_before_retry(retry_delay(retries, retry_after), deadline);
                    retries += 1;
                }
                403 | 429 => return Err(TransportError::RateLimited),
                300..=399 => return Err(TransportError::RedirectBlocked),
                500..=599 => return Err(TransportError::Server { status }),
                _ => return Err(TransportError::UnexpectedStatus { status }),
            }
        }
    }
}

impl HttpGet for GithubClient {
    fn get(&self, url: &str) -> Result<HttpResponse, String> {
        self.fetch(url).map_err(|error| error.to_string())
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

fn transport_error(error: ureq::Error) -> TransportError {
    match error {
        ureq::Error::Timeout(_) => TransportError::Timeout,
        ureq::Error::BodyExceedsLimit(_) => TransportError::BodyTooLarge {
            limit: MAX_BODY_BYTES as usize,
        },
        ureq::Error::Io(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) =>
        {
            TransportError::Timeout
        }
        _ => TransportError::Transport,
    }
}

fn check_with(
    client: &GithubClient,
    current: &Version,
    preference: ReleasePreference,
    ignored: &[String],
    now_unix_secs: u64,
) -> Result<UpdatePlan, UpdateError> {
    let policy = CheckPolicy {
        ignored_versions: ignored.to_vec(),
        user_initiated: true,
        ..CheckPolicy::default()
    };
    let url = client.releases_url(preference);
    match update_check::check_at(
        client,
        &url,
        current,
        &policy,
        now_unix_secs,
        current_target(),
        preference,
    )? {
        CheckResult::Checked(plan) => Ok(plan),
        // `user_initiated` makes throttling impossible here.
        CheckResult::Throttled { .. } => Err(UpdateError::Http),
    }
}

fn current_target() -> Target {
    #[cfg(target_os = "linux")]
    {
        Target::LINUX_X64
    }
    #[cfg(not(target_os = "linux"))]
    {
        Target::WINDOWS_X64
    }
}

/// Inspect the newest GitHub release. Nothing is downloaded or executed; the
/// returned plan validates asset hosts and carries the checksum asset URL.
pub fn check_latest(
    current: &Version,
    preference: ReleasePreference,
    ignored: &[String],
    now_unix_secs: u64,
) -> Result<UpdatePlan, UpdateError> {
    check_with(
        &GithubClient::new(),
        current,
        preference,
        ignored,
        now_unix_secs,
    )
}

/// Production transport for the updater service's whole-body fetches.
///
/// Only allowlisted GitHub hosts are contacted, redirects are never followed,
/// and the body is bounded by the request's expected length. Errors are fixed
/// strings so no URL, header or token can reach the UI.
pub struct UreqFetchTransport {
    agent: ureq::Agent,
}

impl UreqFetchTransport {
    pub fn new() -> Self {
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_recv_response(Some(TOTAL_TIMEOUT))
            .build()
            .into();
        Self { agent }
    }
}

impl Default for UreqFetchTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl crate::update_install::DownloadTransport for UreqFetchTransport {
    fn fetch(
        &self,
        request: &crate::update_install::FetchRequest,
    ) -> Result<crate::update_install::FetchResponse, String> {
        // GitHub serves release assets through a redirect to its asset CDN.
        // Follow it one hop at a time, validating every target.
        let mut current = request.url.clone();
        for _ in 0..=5 {
            update_check::validate_download_url(&current)
                .map_err(|_| "update URL is not allowed".to_owned())?;
            let mut call = self
                .agent
                .get(&current)
                .header("User-Agent", USER_AGENT)
                .header("Accept", "application/octet-stream");
            if request.resume_from > 0 {
                call = call.header("Range", &format!("bytes={}-", request.resume_from));
            }
            let response = call
                .call()
                .map_err(|_| "update request failed".to_owned())?;
            let status = response.status().as_u16();
            if (300..400).contains(&status) {
                let location = response
                    .headers()
                    .get("location")
                    .and_then(|value| value.to_str().ok())
                    .ok_or_else(|| "update redirect has no target".to_owned())?;
                current = location.to_owned();
                continue;
            }
            let mut body = Vec::new();
            use std::io::Read;
            response
                .into_body()
                .into_reader()
                .take(request.expected_len.saturating_add(1))
                .read_to_end(&mut body)
                .map_err(|_| "update body could not be read".to_owned())?;
            return Ok(crate::update_install::FetchResponse { status, body });
        }
        Err("update redirect limit exceeded".to_owned())
    }
}

/// Fetches a vendor tool release document or asset. Redirects are followed one
/// hop at a time and only to allowlisted hosts; bodies are bounded by caller.
pub struct ToolHttp {
    agent: ureq::Agent,
}

impl ToolHttp {
    pub fn new() -> Self {
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_recv_response(Some(TOTAL_TIMEOUT))
            .build()
            .into();
        Self { agent }
    }
}

impl Default for ToolHttp {
    fn default() -> Self {
        Self::new()
    }
}

fn tool_host_allowed(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        host.as_str(),
        "github.com"
            | "api.github.com"
            | "www.gyan.dev"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
    )
}

impl crate::tool_install::HttpGet for ToolHttp {
    fn get(
        &self,
        url: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>, crate::tool_install::ToolInstallError> {
        use crate::tool_install::ToolInstallError;
        let mut current = url.to_owned();
        for _ in 0..=5 {
            if !tool_host_allowed(&current) {
                return Err(ToolInstallError::InvalidUrl);
            }
            let response = self
                .agent
                .get(&current)
                .header("User-Agent", USER_AGENT)
                .header(
                    "Accept",
                    "application/vnd.github+json, application/octet-stream, text/plain",
                )
                .call()
                .map_err(|_| ToolInstallError::Http)?;
            let status = response.status().as_u16();
            if (300..400).contains(&status) {
                let location = response
                    .headers()
                    .get("location")
                    .and_then(|value| value.to_str().ok())
                    .ok_or(ToolInstallError::InvalidUrl)?;
                current = location.to_owned();
                continue;
            }
            if !(200..300).contains(&status) {
                return Err(ToolInstallError::Http);
            }
            let mut body = Vec::new();
            use std::io::Read;
            response
                .into_body()
                .into_reader()
                .take(max_bytes.saturating_add(1))
                .read_to_end(&mut body)
                .map_err(|_| ToolInstallError::Http)?;
            if body.len() as u64 > max_bytes {
                return Err(ToolInstallError::TooLarge);
            }
            return Ok(body);
        }
        Err(ToolInstallError::InvalidUrl)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread::{self, JoinHandle};

    use super::*;

    const SECRET: &str = "never-leak-this-token";
    const HOST: &str = "https://github.com/mheci/nova-player/releases/download";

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

    #[derive(Clone)]
    struct RecordedRequest {
        target: String,
        headers: String,
    }

    struct MockServer {
        base_url: String,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        accepted: mpsc::Receiver<()>,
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
            let (accepted_tx, accepted_rx) = mpsc::channel();
            let responses = Arc::new(Mutex::new(VecDeque::from(responses)));
            let worker_requests = Arc::clone(&requests);
            let worker_stop = Arc::clone(&stop);
            let worker = thread::Builder::new()
                .name("update-transport-test".into())
                .spawn(move || {
                    while !worker_stop.load(Ordering::SeqCst) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                let _ = serve_request(
                                    stream,
                                    &responses,
                                    &worker_requests,
                                    &accepted_tx,
                                );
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
                .recv_timeout(Duration::from_secs(5))
                .expect("mock server never accepted the request");
        }

        fn requests(&self) -> Vec<RecordedRequest> {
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

    fn serve_request(
        mut stream: TcpStream,
        responses: &Mutex<VecDeque<MockResponse>>,
        requests: &Mutex<Vec<RecordedRequest>>,
        accepted: &mpsc::Sender<()>,
    ) -> std::io::Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        let request = read_request(&mut stream)?;
        requests.lock().unwrap().push(request);
        let _ = accepted.send(());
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

    fn read_request(stream: &mut TcpStream) -> std::io::Result<RecordedRequest> {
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
        let target = text
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "missing request target")
            })?
            .to_owned();
        Ok(RecordedRequest {
            target,
            headers: text.to_ascii_lowercase(),
        })
    }

    fn asset(name: &str, url: &str) -> String {
        format!(r#"{{"name":"{name}","size":100,"browser_download_url":"{url}"}}"#)
    }

    fn release(tag: &str, prerelease: bool, assets: &str) -> String {
        format!(
            r#"{{"tag_name":"{tag}","name":"Nova {tag}","prerelease":{prerelease},"draft":false,"html_url":"https://github.com/mheci/nova-player/releases/tag/{tag}","assets":[{assets}]}}"#
        )
    }

    fn assets(tag: &str) -> String {
        [
            asset("SHA256SUMS.txt", &format!("{HOST}/{tag}/SHA256SUMS.txt")),
            asset(
                "NovaPlayer-Setup.exe",
                &format!("{HOST}/{tag}/NovaPlayer-Setup.exe"),
            ),
            asset(
                "NovaPlayer.zip",
                &format!("https://objects.githubusercontent.com/{tag}/NovaPlayer.zip"),
            ),
        ]
        .join(",")
    }

    fn current() -> Version {
        Version::parse("0.2.0").unwrap()
    }

    fn assert_safe(text: &str, base_url: &str) {
        for secret in [SECRET, base_url, API_ORIGIN] {
            assert!(!text.contains(secret), "error leaked {secret}: {text}");
        }
    }

    #[test]
    fn latest_release_uses_the_fixed_endpoint_and_safe_headers() {
        let server = MockServer::start(vec![MockResponse::json(&release(
            "v0.3.0",
            false,
            &assets("v0.3.0"),
        ))]);
        let client = GithubClient::build(&server.base_url, TOTAL_TIMEOUT);
        let plan = check_with(
            &client,
            &current(),
            ReleasePreference::StableOnly,
            &[],
            1_000,
        )
        .unwrap();
        assert!(plan.update_available);
        assert_eq!(plan.latest, Version::parse("0.3.0").unwrap());
        assert_eq!(plan.tag, "v0.3.0");
        assert_eq!(plan.asset.as_ref().unwrap().name, "NovaPlayer.zip");
        let checksums = format!("{HOST}/v0.3.0/SHA256SUMS.txt");
        assert_eq!(plan.checksums_url.as_deref(), Some(checksums.as_str()));

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].target, LATEST_PATH);
        assert!(requests[0]
            .headers
            .contains(&format!("user-agent: {USER_AGENT}")));
        assert!(requests[0].headers.contains(&format!("accept: {ACCEPT}")));
        assert!(!requests[0].headers.contains("authorization"));
    }

    #[test]
    fn prerelease_list_is_selected_from_the_bounded_release_feed() {
        let body = format!(
            "[{},{}]",
            release("v0.3.0", false, &assets("v0.3.0")),
            release("v0.4.0-rc.1", true, &assets("v0.4.0-rc.1"))
        );
        let server = MockServer::start(vec![MockResponse::json(&body), MockResponse::json(&body)]);
        let client = GithubClient::build(&server.base_url, TOTAL_TIMEOUT);
        for (preference, expected) in [
            (ReleasePreference::Newest, "v0.4.0-rc.1"),
            (ReleasePreference::PreferStable, "v0.3.0"),
        ] {
            let plan = check_with(&client, &current(), preference, &[], 1_000).unwrap();
            assert_eq!(plan.tag, expected);
        }
        assert_eq!(server.requests().len(), 2);
        assert!(server
            .requests()
            .iter()
            .all(|request| request.target == RELEASES_QUERY));
        assert_eq!(
            client.releases_url(ReleasePreference::StableOnly),
            format!("{}{LATEST_PATH}", server.base_url)
        );
    }

    #[test]
    fn forbidden_rate_limit_stops_after_bounded_retries() {
        let response = || {
            let mut response = MockResponse::new(403, format!("denied {SECRET}"));
            response.headers.push(("Retry-After", "0".to_owned()));
            response
        };
        let server = MockServer::start(vec![response(), response(), response(), response()]);
        let client = GithubClient::build(&server.base_url, TOTAL_TIMEOUT);
        let error = check_with(
            &client,
            &current(),
            ReleasePreference::StableOnly,
            &[],
            1_000,
        )
        .unwrap_err();
        assert_eq!(error, UpdateError::Http);
        assert_safe(&error.to_string(), &server.base_url);
        assert_eq!(server.requests().len(), 3);
    }

    #[test]
    fn retry_after_is_respected_then_the_request_succeeds() {
        let mut limited = MockResponse::new(429, format!("slow down {SECRET}"));
        limited.headers.push(("Retry-After", "0".to_owned()));
        let server = MockServer::start(vec![
            limited,
            MockResponse::json(&release("v0.3.0", false, &assets("v0.3.0"))),
        ]);
        let client = GithubClient::build(&server.base_url, TOTAL_TIMEOUT);
        let plan = check_with(
            &client,
            &current(),
            ReleasePreference::StableOnly,
            &[],
            1_000,
        )
        .unwrap();
        assert_eq!(plan.tag, "v0.3.0");
        assert_eq!(server.requests().len(), 2);
        let mut headers = HeaderMap::new();
        headers.insert(
            ureq::http::header::RETRY_AFTER,
            "999999".parse::<ureq::http::HeaderValue>().unwrap(),
        );
        assert_eq!(parse_retry_after(&headers), Some(MAX_RETRY_DELAY));
    }

    #[test]
    fn oversized_body_is_rejected_without_leaking_details() {
        let oversized = || MockResponse::new(200, vec![b' '; MAX_BODY_BYTES as usize + 1]);
        let server = MockServer::start(vec![oversized(), oversized()]);
        let client = GithubClient::build(&server.base_url, TOTAL_TIMEOUT);
        let error = check_with(
            &client,
            &current(),
            ReleasePreference::StableOnly,
            &[],
            1_000,
        )
        .unwrap_err();
        assert_eq!(error, UpdateError::Http);
        assert_safe(&error.to_string(), &server.base_url);
        assert_eq!(
            client.fetch(&client.releases_url(ReleasePreference::StableOnly)),
            Err(TransportError::BodyTooLarge {
                limit: MAX_BODY_BYTES as usize
            })
        );
        assert_eq!(server.requests().len(), 2);
    }

    #[test]
    fn malformed_json_is_a_typed_safe_error() {
        let server = MockServer::start(vec![MockResponse::json(&format!("not json {SECRET}"))]);
        let client = GithubClient::build(&server.base_url, TOTAL_TIMEOUT);
        let error = check_with(
            &client,
            &current(),
            ReleasePreference::StableOnly,
            &[],
            1_000,
        )
        .unwrap_err();
        assert_eq!(error, UpdateError::InvalidJson);
        assert_safe(&error.to_string(), &server.base_url);
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn foreign_redirect_is_not_followed() {
        let mut response = MockResponse::new(302, Vec::new());
        response.headers.push((
            "Location",
            format!("https://evil.example/steal?token={SECRET}"),
        ));
        let server = MockServer::start(vec![
            response,
            MockResponse::json(&release("v0.3.0", false, &assets("v0.3.0"))),
        ]);
        let client = GithubClient::build(&server.base_url, TOTAL_TIMEOUT);
        let error = check_with(
            &client,
            &current(),
            ReleasePreference::StableOnly,
            &[],
            1_000,
        )
        .unwrap_err();
        assert_eq!(error, UpdateError::Http);
        assert_safe(&error.to_string(), &server.base_url);
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn slow_response_times_out_without_leaking_details() {
        let mut response = MockResponse::json(&release("v0.3.0", false, &assets("v0.3.0")));
        response.delay = Duration::from_millis(500);
        let server = MockServer::start(vec![response]);
        let client = GithubClient::build(&server.base_url, Duration::from_millis(100));
        let error = check_with(
            &client,
            &current(),
            ReleasePreference::StableOnly,
            &[],
            1_000,
        )
        .unwrap_err();
        assert_eq!(error, UpdateError::Http);
        server.wait_until_accepted();
        assert_safe(&error.to_string(), &server.base_url);
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn foreign_urls_never_reach_the_network() {
        let server = MockServer::start(Vec::new());
        let client = GithubClient::build(&server.base_url, TOTAL_TIMEOUT);
        let error = client
            .get(&format!("https://evil.example/steal?token={SECRET}"))
            .unwrap_err();
        assert_safe(&error, &server.base_url);
        assert!(server.requests().is_empty());
        assert_eq!(GithubClient::new().base_url, API_ORIGIN);
    }
}

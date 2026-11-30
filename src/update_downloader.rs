//! Streaming update download transport.
//!
//! Downloads allowlisted GitHub release assets to a `.part` file, supports
//! Range resume, verifies size and SHA256 through [`update_install::verify_payload`],
//! then fsyncs and renames into the final destination. It never executes or
//! installs anything. Errors never include URLs, headers, tokens or response bodies.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::update_check;
use crate::update_install::{self, DownloadPlan, InstallError};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HEADER_BYTES: usize = 16 * 1024;
const DEFAULT_MAX_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadError {
    InvalidUrl,
    ForeignUrl,
    HttpStatus { status: u16 },
    Transport,
    Timeout,
    Oversized { max: u64 },
    SizeMismatch,
    ChecksumMismatch,
    ResumeRejected,
    Canceled,
    Io,
}

impl fmt::Display for DownloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::InvalidUrl => "download URL is not an allowed https GitHub URL",
            Self::ForeignUrl => "download URL host is not allowed",
            Self::HttpStatus { status } => return write!(f, "download returned HTTP {status}"),
            Self::Transport => "download request failed",
            Self::Timeout => "download timed out",
            Self::Oversized { max } => return write!(f, "download exceeds the {max}-byte limit"),
            Self::SizeMismatch => "downloaded size does not match the release asset",
            Self::ChecksumMismatch => "downloaded bytes do not match SHA256SUMS",
            Self::ResumeRejected => "server did not honor the requested byte range",
            Self::Canceled => "download was canceled",
            Self::Io => "download file operation failed",
        };
        f.write_str(text)
    }
}

impl std::error::Error for DownloadError {}

impl From<InstallError> for DownloadError {
    fn from(value: InstallError) -> Self {
        match value {
            InstallError::SizeMismatch => Self::SizeMismatch,
            InstallError::ChecksumMismatch => Self::ChecksumMismatch,
            InstallError::InvalidUrl => Self::InvalidUrl,
            InstallError::ForeignUrl => Self::ForeignUrl,
            _ => Self::Io,
        }
    }
}

pub type CancelToken = Arc<AtomicBool>;

pub fn cancel_token() -> CancelToken {
    Arc::new(AtomicBool::new(false))
}

pub fn cancel(token: &CancelToken) {
    token.store(true, Ordering::SeqCst);
}

pub fn is_canceled(token: &CancelToken) -> bool {
    token.load(Ordering::SeqCst)
}

pub trait ProgressSink: Send {
    fn on_progress(&mut self, received: u64, total: u64);
}

impl<F: FnMut(u64, u64) + Send> ProgressSink for F {
    fn on_progress(&mut self, received: u64, total: u64) {
        self(received, total);
    }
}

pub struct DownloadRequest<'a> {
    pub url: &'a str,
    pub resume_from: u64,
}

pub struct DownloadResponse {
    pub status: u16,
    pub content_length: Option<u64>,
    pub body: Box<dyn Read + Send + 'static>,
}

/// HTTP boundary. Implementations must not follow redirects and must not
/// surface URLs, headers or tokens through errors.
pub trait DownloadTransport {
    fn fetch(&self, request: &DownloadRequest<'_>) -> Result<DownloadResponse, DownloadError>;
}

pub struct UreqDownloadTransport {
    agent: ureq::Agent,
    allowed_https_hosts: Vec<String>,
    allow_http_origin: Option<String>,
}

impl fmt::Debug for UreqDownloadTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UreqDownloadTransport")
            .finish_non_exhaustive()
    }
}

impl UreqDownloadTransport {
    pub fn new() -> Self {
        Self::build(None)
    }

    fn build(allow_http_origin: Option<String>) -> Self {
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_recv_response(Some(READ_TIMEOUT))
            .max_response_header_size(MAX_HEADER_BYTES)
            .build()
            .into();
        Self {
            agent,
            allowed_https_hosts: vec![
                "github.com".to_owned(),
                "objects.githubusercontent.com".to_owned(),
            ],
            allow_http_origin,
        }
    }

    #[cfg(test)]
    fn for_test_origin(origin: String) -> Self {
        Self::build(Some(origin))
    }

    fn validate_url(&self, url: &str) -> Result<(), DownloadError> {
        if let Some(origin) = &self.allow_http_origin {
            if let Some(path) = url.strip_prefix(origin) {
                if path.starts_with('/') {
                    return Ok(());
                }
            }
        }
        match update_check::validate_download_url(url) {
            Ok(()) => {
                let host = url_host(url).ok_or(DownloadError::InvalidUrl)?;
                if self
                    .allowed_https_hosts
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(host))
                {
                    Ok(())
                } else {
                    Err(DownloadError::ForeignUrl)
                }
            }
            Err(update_check::UpdateError::ForeignHost) => Err(DownloadError::ForeignUrl),
            Err(_) => Err(DownloadError::InvalidUrl),
        }
    }
}

impl Default for UreqDownloadTransport {
    fn default() -> Self {
        Self::new()
    }
}

fn url_host(url: &str) -> Option<&str> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit_once(':').map_or(authority, |(h, _)| h);
    (!host.is_empty()).then_some(host)
}

fn map_transport_error(error: ureq::Error) -> DownloadError {
    match error {
        ureq::Error::Timeout(_) => DownloadError::Timeout,
        ureq::Error::Io(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) =>
        {
            DownloadError::Timeout
        }
        _ => DownloadError::Transport,
    }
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

impl DownloadTransport for UreqDownloadTransport {
    fn fetch(&self, request: &DownloadRequest<'_>) -> Result<DownloadResponse, DownloadError> {
        self.validate_url(request.url)?;
        let mut call = self
            .agent
            .get(request.url)
            .header(
                "User-Agent",
                concat!("nova-player/", env!("CARGO_PKG_VERSION")),
            )
            .header("Accept", "application/octet-stream");
        if request.resume_from > 0 {
            call = call.header("Range", &format!("bytes={}-", request.resume_from));
        }
        let response = call.call().map_err(map_transport_error)?;
        let status = response.status().as_u16();
        let content_length = parse_content_length(response.headers());
        let body = response.into_body().into_reader();
        Ok(DownloadResponse {
            status,
            content_length,
            body: Box::new(body),
        })
    }
}

pub struct DownloadOptions<'a> {
    pub max_bytes: u64,
    pub cancel: Option<&'a CancelToken>,
    pub progress: Option<&'a mut dyn ProgressSink>,
}

impl Default for DownloadOptions<'_> {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            cancel: None,
            progress: None,
        }
    }
}

/// Download an asset described by `plan` to its final destination.
///
/// The file is streamed into `plan.partial_path`, verified with
/// [`update_install::verify_payload`], fsynced, then renamed to
/// `plan.destination`. Returns the verified destination path.
pub fn download_to_path(
    transport: &dyn DownloadTransport,
    plan: &DownloadPlan,
    options: &mut DownloadOptions<'_>,
) -> Result<PathBuf, DownloadError> {
    if plan.expected_size > options.max_bytes {
        return Err(DownloadError::Oversized {
            max: options.max_bytes,
        });
    }
    if is_cancelled(options.cancel) {
        return Err(DownloadError::Canceled);
    }

    let destination = PathBuf::from(&plan.destination);
    let partial = PathBuf::from(&plan.partial_path);
    if let Some(parent) = partial.parent() {
        fs::create_dir_all(parent).map_err(|_| DownloadError::Io)?;
    }

    let existing = partial_len(&partial)?;
    let mut resume_from = match existing {
        Some(len) if len > plan.expected_size => return Err(DownloadError::SizeMismatch),
        Some(len) => len,
        None => 0,
    };

    if resume_from == plan.expected_size {
        let bytes = fs::read(&partial).map_err(|_| DownloadError::Io)?;
        update_install::verify_payload(&bytes, plan)?;
        finalize_verified(&partial, &destination)?;
        report_progress(
            &mut options.progress,
            plan.expected_size,
            plan.expected_size,
        );
        return Ok(destination);
    }

    let request = DownloadRequest {
        url: &plan.url,
        resume_from,
    };
    let mut response = transport.fetch(&request)?;
    match response.status {
        200 if resume_from > 0 => {
            // Server ignored Range; restart from scratch.
            resume_from = 0;
            fs::write(&partial, &[] as &[u8]).map_err(|_| DownloadError::Io)?;
        }
        200 | 206 => {}
        status @ 300..=599 => return Err(DownloadError::HttpStatus { status }),
        status => return Err(DownloadError::HttpStatus { status }),
    }

    if resume_from > 0 && response.status != 206 {
        return Err(DownloadError::ResumeRejected);
    }

    let remaining = plan
        .expected_size
        .checked_sub(resume_from)
        .ok_or(DownloadError::SizeMismatch)?;
    if let Some(len) = response.content_length {
        if len != remaining {
            return Err(DownloadError::SizeMismatch);
        }
    }

    let mut file = if resume_from > 0 && response.status == 206 {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&partial)
            .map_err(|_| DownloadError::Io)?
    } else {
        File::create(&partial).map_err(|_| DownloadError::Io)?
    };

    let mut received = resume_from;
    report_progress(&mut options.progress, received, plan.expected_size);
    let mut buffer = [0_u8; 16 * 1024];
    let mut remaining_to_read = remaining;
    while remaining_to_read > 0 {
        if is_cancelled(options.cancel) {
            return Err(DownloadError::Canceled);
        }
        let step = (buffer.len() as u64).min(remaining_to_read) as usize;
        let count = match response.body.read(&mut buffer[..step]) {
            Ok(0) => return Err(DownloadError::SizeMismatch),
            Ok(count) => count,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(DownloadError::Timeout)
            }
            Err(_) => return Err(DownloadError::Transport),
        };
        file.write_all(&buffer[..count])
            .map_err(|_| DownloadError::Io)?;
        received = received
            .checked_add(count as u64)
            .ok_or(DownloadError::SizeMismatch)?;
        if received > plan.expected_size || received > options.max_bytes {
            return Err(DownloadError::Oversized {
                max: options.max_bytes,
            });
        }
        remaining_to_read = plan
            .expected_size
            .checked_sub(received)
            .ok_or(DownloadError::SizeMismatch)?;
        report_progress(&mut options.progress, received, plan.expected_size);
    }

    // Drain one byte to detect oversize bodies with lying/missing content-length.
    let mut extra = [0_u8; 1];
    match response.body.read(&mut extra) {
        Ok(0) => {}
        Ok(_) => return Err(DownloadError::SizeMismatch),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) =>
        {
            return Err(DownloadError::Timeout)
        }
        Err(_) => return Err(DownloadError::Transport),
    }

    file.flush().map_err(|_| DownloadError::Io)?;
    file.sync_all().map_err(|_| DownloadError::Io)?;
    drop(file);

    let bytes = fs::read(&partial).map_err(|_| DownloadError::Io)?;
    update_install::verify_payload(&bytes, plan)?;
    finalize_verified(&partial, &destination)?;
    Ok(destination)
}

fn is_cancelled(token: Option<&CancelToken>) -> bool {
    token.is_some_and(is_canceled)
}

fn report_progress(progress: &mut Option<&mut dyn ProgressSink>, received: u64, total: u64) {
    if let Some(progress) = progress.as_deref_mut() {
        progress.on_progress(received, total);
    }
}

fn partial_len(path: &Path) -> Result<Option<u64>, DownloadError> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Some(meta.len())),
        Ok(_) => Err(DownloadError::Io),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(DownloadError::Io),
    }
}

fn finalize_verified(partial: &Path, destination: &Path) -> Result<(), DownloadError> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|_| DownloadError::Io)?;
    }
    if destination.exists() {
        fs::remove_file(destination).map_err(|_| DownloadError::Io)?;
    }
    fs::rename(partial, destination).map_err(|_| DownloadError::Io)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    const SECRET: &str = "super-secret-token";

    #[derive(Clone, Debug)]
    struct RecordedRequest {
        _method: String,
        _path: String,
        headers: Vec<(String, String)>,
    }

    impl RecordedRequest {
        fn header(&self, name: &str) -> Option<&str> {
            let needle = name.to_ascii_lowercase();
            self.headers
                .iter()
                .find(|(k, _)| k == &needle)
                .map(|(_, v)| v.as_str())
        }
    }

    struct MockResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        delay: Duration,
    }

    impl MockResponse {
        fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: body.into(),
                delay: Duration::ZERO,
            }
        }

        fn header(mut self, name: &str, value: impl Into<String>) -> Self {
            self.headers.push((name.to_owned(), value.into()));
            self
        }

        fn delay(mut self, delay: Duration) -> Self {
            self.delay = delay;
            self
        }
    }

    struct MockServer {
        origin: String,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        join: Option<thread::JoinHandle<()>>,
    }

    impl MockServer {
        fn start(responses: Vec<MockResponse>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("addr");
            let origin = format!("http://{addr}");
            let requests = Arc::new(Mutex::new(Vec::new()));
            let req_log = Arc::clone(&requests);
            let join = thread::spawn(move || {
                for response in responses {
                    let (mut stream, _) = match listener.accept() {
                        Ok(v) => v,
                        Err(_) => break,
                    };
                    let req = read_request(&mut stream);
                    req_log.lock().expect("lock").push(req);
                    if !response.delay.is_zero() {
                        thread::sleep(response.delay);
                    }
                    let reason = reason(response.status);
                    let mut head = format!(
                        "HTTP/1.1 {} {}\r\nConnection: close\r\nContent-Length: {}\r\n",
                        response.status,
                        reason,
                        response.body.len()
                    );
                    for (k, v) in &response.headers {
                        head.push_str(&format!("{k}: {v}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&response.body);
                    let _ = stream.flush();
                }
            });
            Self {
                origin,
                requests,
                join: Some(join),
            }
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.requests.lock().expect("lock").clone()
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    fn reason(status: u16) -> &'static str {
        match status {
            200 => "OK",
            206 => "Partial Content",
            302 => "Found",
            404 => "Not Found",
            500 => "Internal Server Error",
            _ => "Status",
        }
    }

    fn read_request(stream: &mut TcpStream) -> RecordedRequest {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 1024];
        let mut header_end = None;
        while header_end.is_none() {
            let n = match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            buf.extend_from_slice(&chunk[..n]);
            header_end = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4);
            if buf.len() > 64 * 1024 {
                break;
            }
        }
        let end = header_end.unwrap_or(buf.len());
        let head = String::from_utf8_lossy(&buf[..end]);
        let mut lines = head.lines();
        let request_line = lines.next().unwrap_or("");
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_owned();
        let path = parts.next().unwrap_or("").to_owned();
        let mut headers = Vec::new();
        for line in lines {
            if line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
            }
        }
        RecordedRequest {
            _method: method,
            _path: path,
            headers,
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        dir.push(format!(
            "nova-update-downloader-{name}-{nanos}-{}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn plan_for(dir: &Path, url: String, bytes: &[u8]) -> DownloadPlan {
        let expected_sha256 = update_install::sha256_hex(bytes);
        DownloadPlan {
            url,
            destination: dir.join("asset.bin").to_string_lossy().into_owned(),
            partial_path: dir.join("asset.bin.part").to_string_lossy().into_owned(),
            resume_from: 0,
            expected_size: bytes.len() as u64,
            expected_sha256,
            checksums_url: String::new(),
            checksums_path: String::new(),
        }
    }

    fn transport_for(server: &MockServer) -> UreqDownloadTransport {
        UreqDownloadTransport::for_test_origin(server.origin.clone())
    }

    fn assert_no_secret(err: &DownloadError) {
        let text = err.to_string();
        assert!(!text.contains(SECRET));
        assert!(!text.contains("127.0.0.1"));
        assert!(!text.contains("http://"));
        assert!(!text.contains("https://"));
    }

    struct NoFetchTransport;

    impl DownloadTransport for NoFetchTransport {
        fn fetch(&self, _request: &DownloadRequest<'_>) -> Result<DownloadResponse, DownloadError> {
            panic!("fetch should not be called");
        }
    }

    #[test]
    fn full_download_writes_part_and_renames_after_verify() {
        let body = b"hello-update".to_vec();
        let server =
            MockServer::start(vec![MockResponse::new(200, body.clone())
                .header("Content-Length", body.len().to_string())]);
        let dir = temp_dir("full");
        let plan = plan_for(&dir, format!("{}/asset.bin", server.origin), &body);
        let transport = transport_for(&server);
        let mut progress = Vec::<(u64, u64)>::new();
        let mut sink = |received: u64, total: u64| progress.push((received, total));
        let mut options = DownloadOptions {
            progress: Some(&mut sink),
            ..DownloadOptions::default()
        };

        let path = download_to_path(&transport, &plan, &mut options).expect("download");

        assert_eq!(path, PathBuf::from(&plan.destination));
        assert_eq!(fs::read(&path).expect("read"), body);
        assert!(!Path::new(&plan.partial_path).exists());
        assert_eq!(server.requests().len(), 1);
        assert_eq!(server.requests()[0].header("range"), None);
        assert_eq!(
            progress.last().copied(),
            Some((body.len() as u64, body.len() as u64))
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn resume_uses_range_and_206() {
        let body = b"abcdefghijklmnopqrstuvwxyz".to_vec();
        let split = 10usize;
        let dir = temp_dir("resume");
        let mut plan = plan_for(&dir, String::new(), &body);
        fs::write(&plan.partial_path, &body[..split]).expect("seed part");
        plan.resume_from = split as u64;

        let remaining = body[split..].to_vec();
        let server = MockServer::start(vec![MockResponse::new(206, remaining.clone())
            .header("Content-Length", remaining.len().to_string())]);
        plan.url = format!("{}/asset.bin", server.origin);
        let transport = transport_for(&server);
        let mut options = DownloadOptions::default();

        let path = download_to_path(&transport, &plan, &mut options).expect("resume");

        assert_eq!(fs::read(path).expect("read"), body);
        let req = &server.requests()[0];
        assert_eq!(
            req.header("range"),
            Some(format!("bytes={split}-").as_str())
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn wrong_hash_is_rejected() {
        let body = b"payload".to_vec();
        let server =
            MockServer::start(vec![MockResponse::new(200, body.clone())
                .header("Content-Length", body.len().to_string())]);
        let dir = temp_dir("bad-hash");
        let mut plan = plan_for(&dir, format!("{}/asset.bin", server.origin), &body);
        plan.expected_sha256 = "0".repeat(64);
        let transport = transport_for(&server);
        let mut options = DownloadOptions::default();

        let err = download_to_path(&transport, &plan, &mut options).expect_err("must fail");
        assert_eq!(err, DownloadError::ChecksumMismatch);
        assert!(!Path::new(&plan.destination).exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn size_mismatch_is_rejected() {
        let body = b"short".to_vec();
        let server =
            MockServer::start(vec![MockResponse::new(200, body.clone())
                .header("Content-Length", body.len().to_string())]);
        let dir = temp_dir("size");
        let mut plan = plan_for(&dir, format!("{}/asset.bin", server.origin), &body);
        plan.expected_size = 99;
        plan.expected_sha256 = update_install::sha256_hex(&vec![b'x'; 99]);
        let transport = transport_for(&server);
        let mut options = DownloadOptions::default();

        let err = download_to_path(&transport, &plan, &mut options).expect_err("must fail");
        assert_eq!(err, DownloadError::SizeMismatch);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn http_404_is_reported() {
        let server = MockServer::start(vec![MockResponse::new(404, b"nope".to_vec())]);
        let dir = temp_dir("404");
        let body = b"abc".to_vec();
        let plan = plan_for(&dir, format!("{}/missing.bin", server.origin), &body);
        let transport = transport_for(&server);
        let mut options = DownloadOptions::default();

        let err = download_to_path(&transport, &plan, &mut options).expect_err("must fail");
        assert_eq!(err, DownloadError::HttpStatus { status: 404 });
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn oversized_download_is_rejected() {
        let body = vec![b'x'; 32];
        let dir = temp_dir("oversized");
        let plan = plan_for(
            &dir,
            "https://github.com/mheci/nova-player/releases/download/v0.3.0/asset.bin".to_owned(),
            &body,
        );
        let mut options = DownloadOptions {
            max_bytes: 8,
            ..DownloadOptions::default()
        };

        let err = download_to_path(&NoFetchTransport, &plan, &mut options).expect_err("must fail");
        assert_eq!(err, DownloadError::Oversized { max: 8 });
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn timeout_is_reported() {
        let body = b"late".to_vec();
        let server = MockServer::start(vec![MockResponse::new(200, body.clone())
            .header("Content-Length", body.len().to_string())
            .delay(Duration::from_millis(600))]);
        let dir = temp_dir("timeout");
        let plan = plan_for(&dir, format!("{}/asset.bin", server.origin), &body);
        let mut transport = transport_for(&server);
        transport.agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_millis(200)))
            .timeout_recv_response(Some(Duration::from_millis(200)))
            .timeout_global(Some(Duration::from_millis(200)))
            .build()
            .into();
        let mut options = DownloadOptions::default();

        let err = download_to_path(&transport, &plan, &mut options).expect_err("must fail");
        assert_eq!(err, DownloadError::Timeout);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cancel_stops_download() {
        let body = vec![b'a'; 256 * 1024];
        let dir = temp_dir("cancel");
        let plan = plan_for(
            &dir,
            "https://github.com/mheci/nova-player/releases/download/v0.3.0/asset.bin".to_owned(),
            &body,
        );
        let token = cancel_token();
        cancel(&token);
        let mut options = DownloadOptions {
            cancel: Some(&token),
            ..DownloadOptions::default()
        };

        let err = download_to_path(&NoFetchTransport, &plan, &mut options).expect_err("must fail");
        assert_eq!(err, DownloadError::Canceled);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn foreign_redirect_is_not_followed() {
        let server = MockServer::start(vec![MockResponse::new(302, Vec::new()).header(
            "Location",
            format!("https://evil.example/steal?token={SECRET}"),
        )]);
        let dir = temp_dir("redirect");
        let body = b"abc".to_vec();
        let plan = plan_for(&dir, format!("{}/asset.bin", server.origin), &body);
        let transport = transport_for(&server);
        let mut options = DownloadOptions::default();

        let err = download_to_path(&transport, &plan, &mut options).expect_err("must fail");
        assert_eq!(err, DownloadError::HttpStatus { status: 302 });
        assert_no_secret(&err);
        assert_eq!(server.requests().len(), 1);
        let _ = fs::remove_dir_all(dir);
    }
}

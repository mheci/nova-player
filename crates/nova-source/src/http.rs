//! HTTP range source.
//!
//! Length comes from a `HEAD` probe, falling back to a `Range: bytes=0-0`
//! request. Redirects are followed manually so every hop can be validated:
//! only `http`/`https`, no `https` to `http` downgrade, no embedded userinfo,
//! and no raw control characters or whitespace. The chain is capped at five.
//! Logs contain only the redacted scheme/host label and status.

use crate::error::SourceError;
use crate::redact::redact_url;
use crate::{ByteSource, HTTP_MAX_REDIRECTS, MAX_READ};
use std::io::{self, Read};
use std::net::{IpAddr, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use url::Url;

#[cfg(test)]
#[path = "../../../tools/fuzz_harness.rs"]
mod harness;

pub(crate) type HttpResponse = ureq::http::Response<ureq::Body>;

#[derive(Clone, Copy)]
enum RequestKind<'a> {
    Head,
    Get { range: &'a str },
}

impl RequestKind<'_> {
    fn label(self) -> &'static str {
        match self {
            Self::Head => "head",
            Self::Get { .. } => "get",
        }
    }
}

/// HTTP source limits.
#[derive(Clone, Debug)]
pub struct HttpConfig {
    /// End-to-end timeout for one probe or read, including redirects and body.
    pub timeout: Duration,
    /// Connection and TLS handshake budget.
    pub connect_timeout: Duration,
    /// Maximum bytes per `read_at` call. Clamped to [`MAX_READ`].
    pub max_read: usize,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(5),
            max_read: MAX_READ,
        }
    }
}

#[derive(Default)]
struct EntityValidator {
    etag: Option<String>,
    last_modified: Option<String>,
}

/// A seekable byte source backed by HTTP range requests.
///
/// Memory use is one caller buffer per read plus ureq's bounded connection
/// buffers. No response body is ever collected into an unbounded `Vec`.
pub struct HttpRangeSource {
    url: Url,
    effective_url: Mutex<Url>,
    label: String,
    agent: ureq::Agent,
    length: Mutex<Option<u64>>,
    validator: Mutex<EntityValidator>,
    cancel: AtomicBool,
    config: HttpConfig,
    public_only: bool,
    initial_is_public: bool,
}

impl HttpRangeSource {
    /// Open with default timeouts and the hard read cap.
    pub fn open(url: impl Into<String>) -> Result<Self, SourceError> {
        Self::open_with_config(url, HttpConfig::default())
    }

    /// Open restricting initial and redirected destinations strictly to public/global IP addresses.
    pub fn open_public(url: impl Into<String>) -> Result<Self, SourceError> {
        Self::open_public_with_config(url, HttpConfig::default())
    }

    /// Open with explicit limits, rejecting all private, loopback, and link-local destinations.
    pub fn open_public_with_config(
        url: impl Into<String>,
        config: HttpConfig,
    ) -> Result<Self, SourceError> {
        Self::open_inner(url, config, true)
    }

    /// Open with explicit limits. `max_read` must be non-zero and is clamped to [`MAX_READ`].
    pub fn open_with_config(
        url: impl Into<String>,
        config: HttpConfig,
    ) -> Result<Self, SourceError> {
        Self::open_inner(url, config, false)
    }

    fn open_inner(
        url: impl Into<String>,
        config: HttpConfig,
        public_only: bool,
    ) -> Result<Self, SourceError> {
        if config.max_read == 0 {
            return Err(SourceError::ReadTooLarge { max: 0 });
        }
        let raw_url = url.into();
        let url = parse_url(&raw_url)?;
        let initial_ips = resolve_and_validate_url_ips(&url, public_only, false)?;
        let initial_is_public = initial_ips.iter().all(|ip| !is_private_or_local_ip(*ip));
        let config = HttpConfig {
            max_read: config.max_read.min(MAX_READ),
            ..config
        };
        let agent = build_agent(&config);
        let source = Self {
            label: redact_url(url.as_str()),
            effective_url: Mutex::new(url.clone()),
            url,
            agent,
            length: Mutex::new(None),
            validator: Mutex::new(EntityValidator::default()),
            cancel: AtomicBool::new(false),
            config,
            public_only,
            initial_is_public,
        };
        let length = source.probe()?;
        *source.length.lock().map_err(|_| SourceError::Poisoned)? = length;
        Ok(source)
    }

    /// Redacted `scheme://host` label, safe for logs.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Configured maximum bytes accepted per `read_at` call.
    pub fn max_read(&self) -> usize {
        self.config.max_read
    }

    /// Whether [`ByteSource::cancel`] has been invoked on this source.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled()
    }

    /// Lowercase file extension of the post-redirect effective URL path (ignoring
    /// query and fragment), or `None` when the effective path has no extension.
    /// Safe to pass to container probes without exposing the URL.
    pub fn path_extension(&self) -> Option<String> {
        let guard = self.effective_url.lock().ok()?;
        let name = guard.path_segments()?.next_back()?;
        let ext = Path::new(name).extension()?.to_str()?;
        if ext.is_empty() {
            None
        } else {
            Some(ext.to_ascii_lowercase())
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    fn length(&self) -> Result<Option<u64>, SourceError> {
        self.length
            .lock()
            .map(|length| *length)
            .map_err(|_| SourceError::Poisoned)
    }

    /// Record a length learned from a response. Conflicting values are an error.
    fn note_length(&self, actual: u64) -> Result<(), SourceError> {
        let mut length = self.length.lock().map_err(|_| SourceError::Poisoned)?;
        match *length {
            Some(expected) if expected != actual => {
                Err(SourceError::LengthMismatch { expected, actual })
            }
            Some(_) => Ok(()),
            None => {
                *length = Some(actual);
                Ok(())
            }
        }
    }

    /// Pin strong `ETag` or `Last-Modified` validators and reject representation swaps.
    fn note_validator(&self, response: &HttpResponse) -> Result<(), SourceError> {
        let resp_etag = header(response, "etag")
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let resp_last_mod = header(response, "last-modified")
            .map(str::trim)
            .filter(|v| !v.is_empty());
        if resp_etag.is_none() && resp_last_mod.is_none() {
            return Ok(());
        }
        let mut guard = self.validator.lock().map_err(|_| SourceError::Poisoned)?;
        if let Some(etag) = resp_etag {
            let is_weak = etag.starts_with("W/") || etag.starts_with("w/");
            if let Some(expected) = guard.etag.as_deref() {
                if is_weak || expected != etag {
                    return Err(SourceError::FileChanged);
                }
            } else if !is_weak {
                guard.etag = Some(etag.to_owned());
            }
        }
        if guard.etag.is_none() {
            if let Some(last_mod) = resp_last_mod {
                if let Some(expected) = guard.last_modified.as_deref() {
                    if expected != last_mod {
                        return Err(SourceError::FileChanged);
                    }
                } else {
                    guard.last_modified = Some(last_mod.to_owned());
                }
            }
        }
        Ok(())
    }

    /// Execute one request, following validated redirects up to the cap.
    fn send(&self, kind: RequestKind<'_>) -> Result<HttpResponse, SourceError> {
        let mut current = self.url.clone();
        let mut redirects = 0u32;
        loop {
            if self.cancelled() {
                return Err(SourceError::Cancelled);
            }
            let forbid_private = self.public_only || (redirects > 0 && self.initial_is_public);
            let resolved_ips =
                resolve_and_validate_url_ips(&current, forbid_private, redirects > 0)?;

            // Pin the validated IP on plain-HTTP domain requests so ureq cannot
            // perform a second DNS lookup (preventing DNS rebinding).
            let (request_url, host_override) = if current.scheme() == "http"
                && matches!(current.host(), Some(url::Host::Domain(_)))
            {
                if let Some(&first_ip) = resolved_ips.first() {
                    let authority = current.authority().to_owned();
                    let mut pinned = current.clone();
                    if pinned.set_ip_host(first_ip).is_ok() {
                        (pinned, Some(authority))
                    } else {
                        (current.clone(), None)
                    }
                } else {
                    (current.clone(), None)
                }
            } else {
                (current.clone(), None)
            };

            let response = match kind {
                RequestKind::Head => {
                    let req = self
                        .agent
                        .head(request_url.as_str())
                        .header("Accept-Encoding", "identity");
                    let req = if let Some(ref host) = host_override {
                        req.header("Host", host)
                    } else {
                        req
                    };
                    req.call()
                }
                RequestKind::Get { range } => {
                    let req = self
                        .agent
                        .get(request_url.as_str())
                        .header("Range", range)
                        .header("Accept-Encoding", "identity");
                    let req = if let Some(ref host) = host_override {
                        req.header("Host", host)
                    } else {
                        req
                    };
                    req.call()
                }
            }
            .map_err(|error| self.map_transport(error))?;

            let status = response.status().as_u16();
            if is_redirect(status) {
                if redirects >= HTTP_MAX_REDIRECTS {
                    return Err(SourceError::RedirectLimit);
                }
                let location = header(&response, "location")
                    .ok_or(SourceError::RedirectRejected("missing location"))?;
                let next = resolve_redirect(&current, location)?;
                log::debug!(
                    "redirect status {status} {} -> {}",
                    redact_url(current.as_str()),
                    redact_url(next.as_str())
                );
                current = next;
                redirects = redirects
                    .checked_add(1)
                    .ok_or(SourceError::OffsetOverflow)?;
                continue;
            }

            if let Ok(mut eff) = self.effective_url.lock() {
                *eff = current.clone();
            }
            if matches!(status, 200 | 206) {
                self.note_validator(&response)?;
            }

            log::debug!(
                "{} {} status {status}",
                kind.label(),
                redact_url(current.as_str())
            );
            return Ok(response);
        }
    }

    fn probe(&self) -> Result<Option<u64>, SourceError> {
        let response = self.send(RequestKind::Head)?;
        let status = response.status().as_u16();

        match status {
            200 | 204 => {
                if let Some(content_length) = content_length(&response) {
                    if content_length > 0 {
                        return Ok(Some(content_length));
                    }
                }
            }
            206 => {
                if let Some(range) =
                    header(&response, "content-range").and_then(parse_content_range)
                {
                    if range.start == 0 {
                        return Ok(range.total);
                    }
                }
            }
            403 | 404 | 405 | 416 | 501 => {}
            _ => return Err(SourceError::HttpStatus(status)),
        }

        self.probe_range()
    }

    fn probe_range(&self) -> Result<Option<u64>, SourceError> {
        let response = self.send(RequestKind::Get { range: "bytes=0-0" })?;
        let status = response.status().as_u16();

        match status {
            206 => {
                let range = header(&response, "content-range")
                    .and_then(parse_content_range)
                    .ok_or(SourceError::RangeMismatch)?;
                if range.start != 0 {
                    return Err(SourceError::RangeMismatch);
                }
                Ok(range.total)
            }
            200 => Ok(content_length(&response)),
            416 => Ok(header(&response, "content-range").and_then(parse_unsatisfied_total)),
            _ => Err(SourceError::HttpStatus(status)),
        }
    }

    fn read_partial(
        &self,
        response: &mut HttpResponse,
        offset: u64,
        want: u64,
        buf: &mut [u8],
    ) -> Result<usize, SourceError> {
        let range_header = header(response, "content-range").ok_or(SourceError::RangeMismatch)?;
        let range = parse_content_range(range_header).ok_or(SourceError::RangeMismatch)?;
        if range.start != offset {
            return Err(SourceError::RangeMismatch);
        }
        let span = range
            .end
            .checked_sub(range.start)
            .and_then(|delta| delta.checked_add(1))
            .ok_or(SourceError::OffsetOverflow)?;
        if span > want {
            return Err(SourceError::RangeMismatch);
        }
        if let Some(total) = range.total {
            self.note_length(total)?;
        }
        if let Some(length) = self.length()? {
            let end = offset
                .checked_add(span)
                .ok_or(SourceError::OffsetOverflow)?;
            if end > length {
                return Err(SourceError::LengthMismatch {
                    expected: length,
                    actual: end,
                });
            }
        }
        if let Some(content_length) = content_length(response) {
            if content_length != span {
                return Err(SourceError::HeaderMismatch);
            }
        }

        let count = usize::try_from(span).map_err(|_| SourceError::ReadTooLarge {
            max: self.config.max_read,
        })?;
        let mut reader = response.body_mut().as_reader();
        read_exact_body(&mut reader, &mut buf[..count], span, &self.cancel)
    }

    fn read_whole(
        &self,
        response: &mut HttpResponse,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, SourceError> {
        if offset != 0 {
            return Err(SourceError::RangeIgnored);
        }
        if let Some(content_length) = content_length(response) {
            self.note_length(content_length)?;
        }
        let length = self.length()?;
        let want = match length {
            Some(length) => usize::try_from(length.min(buf.len() as u64)).map_err(|_| {
                SourceError::ReadTooLarge {
                    max: self.config.max_read,
                }
            })?,
            None => buf.len(),
        };
        if want == 0 {
            return Ok(0);
        }

        let mut reader = response.body_mut().as_reader();
        let length_known = self.length()?.is_some();
        let mut filled = 0usize;
        while filled < want {
            if self.cancelled() {
                return Err(SourceError::Cancelled);
            }
            match reader.read(&mut buf[filled..want]) {
                Ok(0) => break,
                Ok(n) => {
                    filled = filled.checked_add(n).ok_or(SourceError::OffsetOverflow)?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && length_known => {
                    return Err(SourceError::ShortBody {
                        expected: want as u64,
                        received: filled as u64,
                    });
                }
                Err(e) => return Err(map_read_io(e, &self.cancel)),
            }
        }

        if filled < want && length_known {
            return Err(SourceError::ShortBody {
                expected: want as u64,
                received: filled as u64,
            });
        }
        Ok(filled)
    }

    fn handle_416(&self, response: &HttpResponse, offset: u64) -> Result<usize, SourceError> {
        if let Some(total) = header(response, "content-range").and_then(parse_unsatisfied_total) {
            self.note_length(total)?;
        }
        if let Some(length) = self.length()? {
            if offset >= length {
                return Ok(0);
            }
        }
        Err(SourceError::RangeNotSatisfiable)
    }

    fn map_transport(&self, error: ureq::Error) -> SourceError {
        if self.cancelled() {
            return SourceError::Cancelled;
        }
        match error {
            ureq::Error::Timeout(_) => SourceError::Timeout,
            ureq::Error::TooManyRedirects => SourceError::RedirectLimit,
            ureq::Error::BadUri(_) => SourceError::InvalidUrl,
            ureq::Error::HostNotFound => SourceError::Transport("host not found"),
            ureq::Error::ConnectionFailed => SourceError::Transport("connection failed"),
            ureq::Error::Protocol(_) => SourceError::Transport("protocol"),
            ureq::Error::Tls(_) | ureq::Error::Rustls(_) => SourceError::Transport("tls"),
            ureq::Error::Io(error) => map_read_io(error, &self.cancel),
            _ => SourceError::Transport("http"),
        }
    }
}

impl std::fmt::Debug for HttpRangeSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRangeSource")
            .field("label", &self.label)
            .field("length", &self.length().ok().flatten())
            .finish_non_exhaustive()
    }
}

impl ByteSource for HttpRangeSource {
    fn len(&self) -> Option<u64> {
        self.length().ok().flatten()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, SourceError> {
        if buf.is_empty() {
            return Ok(0);
        }
        if buf.len() > self.config.max_read {
            return Err(SourceError::ReadTooLarge {
                max: self.config.max_read,
            });
        }
        if self.cancelled() {
            return Err(SourceError::Cancelled);
        }
        let length = self.length()?;
        if let Some(length) = length {
            if offset >= length {
                return Ok(0);
            }
        }
        let want = match length {
            Some(length) => usize::try_from((length - offset).min(buf.len() as u64))
                .map_err(|_| SourceError::OffsetOverflow)?,
            None => buf.len(),
        };
        if want == 0 {
            return Ok(0);
        }
        let last = offset
            .checked_add(want as u64)
            .and_then(|end| end.checked_sub(1))
            .ok_or(SourceError::OffsetOverflow)?;
        let range = format!("bytes={offset}-{last}");

        let mut response = self.send(RequestKind::Get { range: &range })?;
        let status = response.status().as_u16();

        match status {
            206 => self.read_partial(&mut response, offset, want as u64, buf),
            200 => self.read_whole(&mut response, offset, buf),
            416 => self.handle_416(&response, offset),
            _ => Err(SourceError::HttpStatus(status)),
        }
    }

    fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.agent.clone().shutdown();
    }
}

struct ContentRange {
    start: u64,
    end: u64,
    total: Option<u64>,
}

fn parse_content_range(value: &str) -> Option<ContentRange> {
    let rest = strip_bytes_unit(value)?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.trim().parse::<u64>().ok()?;
    let end = end.trim().parse::<u64>().ok()?;
    if end < start {
        return None;
    }
    let total = if total.trim() == "*" {
        None
    } else {
        Some(total.trim().parse::<u64>().ok()?)
    };
    if let Some(total) = total {
        if end >= total {
            return None;
        }
    }
    Some(ContentRange { start, end, total })
}

fn parse_unsatisfied_total(value: &str) -> Option<u64> {
    let rest = strip_bytes_unit(value)?;
    rest.strip_prefix("*/")?.trim().parse::<u64>().ok()
}

fn strip_bytes_unit(value: &str) -> Option<&str> {
    let bytes = value.as_bytes();
    if bytes.len() < 5 || !bytes[..5].eq_ignore_ascii_case(b"bytes") {
        return None;
    }
    Some(value[5..].trim_start())
}

pub(crate) fn header<'a>(response: &'a HttpResponse, name: &str) -> Option<&'a str> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
}

fn content_length(response: &HttpResponse) -> Option<u64> {
    header(response, "content-length").and_then(|value| value.trim().parse().ok())
}

fn read_exact_body(
    reader: &mut impl Read,
    buf: &mut [u8],
    expected: u64,
    cancel: &AtomicBool,
) -> Result<usize, SourceError> {
    let mut filled = 0usize;
    while filled < buf.len() {
        if cancel.load(Ordering::SeqCst) {
            return Err(SourceError::Cancelled);
        }
        match reader.read(&mut buf[filled..]) {
            Ok(0) => {
                return Err(SourceError::ShortBody {
                    expected,
                    received: filled as u64,
                });
            }
            Ok(n) => {
                filled = filled.checked_add(n).ok_or(SourceError::OffsetOverflow)?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(SourceError::ShortBody {
                    expected,
                    received: filled as u64,
                });
            }
            Err(e) => return Err(map_read_io(e, cancel)),
        }
    }
    Ok(filled)
}

fn map_read_io(error: io::Error, cancel: &AtomicBool) -> SourceError {
    if cancel.load(Ordering::SeqCst) {
        return SourceError::Cancelled;
    }
    if let Some(inner) = error.get_ref() {
        if matches!(
            inner.downcast_ref::<ureq::Error>(),
            Some(ureq::Error::Timeout(_))
        ) {
            return SourceError::Timeout;
        }
    }
    match error.kind() {
        io::ErrorKind::TimedOut => SourceError::Timeout,
        _ => SourceError::Transport("io"),
    }
}

fn has_control_or_whitespace(value: &str) -> bool {
    value
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
}

fn authority_of(rest: &str) -> &str {
    rest.split(['/', '?', '#']).next().unwrap_or_default()
}

fn location_authority(location: &str) -> Option<&str> {
    if let Some((_, rest)) = location.split_once("://") {
        Some(authority_of(rest))
    } else {
        location.strip_prefix("//").map(authority_of)
    }
}

pub(crate) fn parse_url(raw: &str) -> Result<Url, SourceError> {
    if has_control_or_whitespace(raw) {
        return Err(SourceError::InvalidUrl);
    }
    let (scheme, rest) = raw.split_once("://").ok_or(SourceError::InvalidUrl)?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(SourceError::UnsupportedScheme);
    }
    let authority = authority_of(rest);
    if authority.is_empty() || authority.contains('@') {
        return Err(SourceError::InvalidUrl);
    }
    let mut url = Url::parse(raw).map_err(|_| SourceError::InvalidUrl)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(SourceError::UnsupportedScheme);
    }
    if url.authority().contains('@') || !url.username().is_empty() || url.password().is_some() {
        return Err(SourceError::InvalidUrl);
    }
    if url.host_str().is_none() {
        return Err(SourceError::InvalidUrl);
    }
    url.set_fragment(None);
    Ok(url)
}

pub(crate) fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

pub(crate) fn resolve_redirect(base: &Url, location: &str) -> Result<Url, SourceError> {
    if has_control_or_whitespace(location) {
        return Err(SourceError::RedirectRejected("control characters"));
    }
    if let Some(authority) = location_authority(location) {
        if authority.is_empty() {
            return Err(SourceError::RedirectRejected("missing host"));
        }
        if authority.contains('@') {
            return Err(SourceError::RedirectRejected("userinfo"));
        }
    }
    let mut next = base
        .join(location)
        .map_err(|_| SourceError::RedirectRejected("invalid location"))?;
    validate_redirect(base, &next)?;
    next.set_fragment(None);
    Ok(next)
}

fn validate_redirect(base: &Url, next: &Url) -> Result<(), SourceError> {
    if !matches!(next.scheme(), "http" | "https") {
        return Err(SourceError::RedirectRejected("scheme"));
    }
    if base.scheme() == "https" && next.scheme() == "http" {
        return Err(SourceError::RedirectRejected("https downgrade"));
    }
    if has_control_or_whitespace(next.as_str()) {
        return Err(SourceError::RedirectRejected("control characters"));
    }
    if next.authority().contains('@') || !next.username().is_empty() || next.password().is_some() {
        return Err(SourceError::RedirectRejected("userinfo"));
    }
    if next.host_str().is_none() {
        return Err(SourceError::RedirectRejected("missing host"));
    }
    Ok(())
}

fn is_always_forbidden_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            v4.is_unspecified()
                || v4.octets()[0] == 0
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
        }
        IpAddr::V6(v6) => v6.is_unspecified() || v6.is_unicast_link_local() || v6.is_multicast(),
    }
}

fn is_private_or_local_ip(ip: IpAddr) -> bool {
    if is_always_forbidden_ip(ip) {
        return true;
    }
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            let is_cgnat = octets[0] == 100 && (octets[1] & 0xc0) == 64;
            let is_benchmark = octets[0] == 198 && (octets[1] & 0xfe) == 18;
            v4.is_loopback() || v4.is_private() || v4.is_documentation() || is_cgnat || is_benchmark
        }
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local(),
    }
}

fn resolve_and_validate_url_ips(
    url: &Url,
    forbid_private: bool,
    is_redirect_hop: bool,
) -> Result<Vec<IpAddr>, SourceError> {
    let port = url.port_or_known_default().unwrap_or(80);
    let ips: Vec<IpAddr> = match url.host() {
        Some(url::Host::Ipv4(v4)) => vec![IpAddr::V4(v4)],
        Some(url::Host::Ipv6(v6)) => vec![IpAddr::V6(v6)],
        Some(url::Host::Domain(domain)) => (domain, port)
            .to_socket_addrs()
            .map_err(|_| SourceError::Transport("host not found"))?
            .map(|sa| sa.ip())
            .collect(),
        None => return Err(SourceError::InvalidUrl),
    };
    if ips.is_empty() {
        return Err(SourceError::Transport("host not found"));
    }
    for &ip in &ips {
        if is_always_forbidden_ip(ip) {
            return Err(if is_redirect_hop {
                SourceError::RedirectRejected("forbidden address")
            } else {
                SourceError::Transport("forbidden address")
            });
        }
        if forbid_private && is_private_or_local_ip(ip) {
            return Err(if is_redirect_hop {
                SourceError::RedirectRejected("private address")
            } else {
                SourceError::Transport("private address")
            });
        }
    }
    Ok(ips)
}

pub(crate) fn build_agent(config: &HttpConfig) -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .max_response_header_size(16 * 1024)
        .max_idle_connections(2)
        .max_idle_connections_per_host(1)
        .max_idle_age(Duration::from_secs(5))
        .timeout_global(Some(config.timeout))
        .timeout_connect(Some(config.connect_timeout.min(config.timeout)))
        .timeout_recv_response(Some(config.timeout))
        .timeout_recv_body(Some(config.timeout))
        .timeout_per_read(Some(config.timeout))
        .build()
        .into()
}

#[cfg(test)]
mod tests {
    use super::{
        harness, has_control_or_whitespace, parse_content_range, parse_unsatisfied_total,
        parse_url, resolve_redirect,
    };
    use crate::error::SourceError;
    use url::Url;

    #[test]
    fn parses_content_range() {
        let range = parse_content_range("bytes 10-19/100").expect("valid range");
        assert_eq!(range.start, 10);
        assert_eq!(range.end, 19);
        assert_eq!(range.total, Some(100));

        let unknown = parse_content_range("BYTES 0-0/*").expect("valid range");
        assert_eq!(unknown.total, None);

        assert!(parse_content_range("bytes 20-10/100").is_none());
        assert!(parse_content_range("bytes 0-100/100").is_none());
        assert!(parse_content_range("items 0-1/2").is_none());
        assert!(parse_content_range("bytes 0-1").is_none());
    }

    #[test]
    fn parses_unsatisfied_range() {
        assert_eq!(parse_unsatisfied_total("bytes */0"), Some(0));
        assert_eq!(parse_unsatisfied_total("bytes */1234"), Some(1234));
        assert_eq!(parse_unsatisfied_total("bytes */"), None);
    }

    #[test]
    fn validates_scheme_and_host() {
        assert!(parse_url("http://127.0.0.1:1/x").is_ok());
        assert!(parse_url("HTTPS://example.com/x").is_ok());
        assert!(matches!(
            parse_url("file:///tmp/x"),
            Err(SourceError::UnsupportedScheme)
        ));
        assert!(matches!(
            parse_url("https:///x"),
            Err(SourceError::InvalidUrl)
        ));
        assert!(matches!(
            parse_url("example.com/x"),
            Err(SourceError::InvalidUrl)
        ));
    }

    #[test]
    fn rejects_control_chars_and_whitespace() {
        for value in [
            "https://example.com/a b",
            "https://example.com/a\tb",
            "https://example.com/a\nb",
            "https://example.com/a\rb",
            "https://example.com/a\u{7f}b",
            " https://example.com/a",
        ] {
            assert!(
                matches!(parse_url(value), Err(SourceError::InvalidUrl)),
                "{value:?}"
            );
        }
    }

    #[test]
    fn rejects_userinfo() {
        for value in [
            "https://user@example.com/x",
            "https://user:pass@example.com/x",
            "https://:pass@example.com/x",
            "https://@example.com/x",
        ] {
            assert!(
                matches!(parse_url(value), Err(SourceError::InvalidUrl)),
                "{value:?}"
            );
        }
    }

    #[test]
    fn adv_downgrade_redirect_rejected() {
        let base = Url::parse("https://example.com/video").expect("base url");
        let error = resolve_redirect(&base, "http://example.com/video").unwrap_err();
        assert!(matches!(
            error,
            SourceError::RedirectRejected("https downgrade")
        ));
    }

    #[test]
    fn rejects_unsupported_redirect_scheme() {
        let base = Url::parse("http://example.com/video").expect("base url");
        let error = resolve_redirect(&base, "ftp://example.com/video").unwrap_err();
        assert!(matches!(error, SourceError::RedirectRejected("scheme")));
    }

    #[test]
    fn rejects_redirect_userinfo_and_control_chars() {
        let base = Url::parse("http://example.com/video").expect("base url");
        let userinfo = resolve_redirect(&base, "http://user:pass@example.com/x").unwrap_err();
        assert!(matches!(
            userinfo,
            SourceError::RedirectRejected("userinfo")
        ));
        let control = resolve_redirect(&base, "/bad path").unwrap_err();
        assert!(matches!(
            control,
            SourceError::RedirectRejected("control characters")
        ));
    }

    fn assert_safe(url: &Url, base: Option<&Url>) {
        assert!(matches!(url.scheme(), "http" | "https"));
        assert!(url.host_str().is_some());
        assert!(url.fragment().is_none());
        assert!(!url.authority().contains('@'));
        assert!(url.username().is_empty() && url.password().is_none());
        assert!(!has_control_or_whitespace(url.as_str()));
        if let Some(base) = base {
            assert!(base.scheme() != "https" || url.scheme() != "http");
        }
    }

    #[test]
    fn malformed_range_and_url_inputs_never_panic_or_leak_unsafe_urls() {
        std::env::set_var("NOVA_MUTE", "1");
        assert!(harness::seeds_cover_all_patterns());
        let bases = [
            Url::parse("http://example.com/video").unwrap(),
            Url::parse("https://example.com/video").unwrap(),
        ];
        let mut saw_content_range = false;
        let mut saw_unsatisfied_range = false;
        let mut saw_valid_url = false;
        let mut saw_valid_redirect = false;
        for &seed in harness::SEEDS {
            for &len in harness::LENGTHS {
                let input = harness::text(seed, len);
                if let Some(range) = parse_content_range(&input) {
                    saw_content_range = true;
                    assert!(range.start <= range.end);
                    assert!(range.total.is_none_or(|total| range.end < total));
                }
                if parse_unsatisfied_total(&input).is_some() {
                    saw_unsatisfied_range = true;
                }
                if let Ok(url) = parse_url(&input) {
                    saw_valid_url = true;
                    assert_safe(&url, None);
                }
                for base in &bases {
                    if let Ok(url) = resolve_redirect(base, &input) {
                        saw_valid_redirect = true;
                        assert_safe(&url, Some(base));
                    }
                }
            }
        }
        assert!(
            saw_content_range,
            "corpus must exercise valid Content-Range"
        );
        assert!(
            saw_unsatisfied_range,
            "corpus must exercise unsatisfied Content-Range"
        );
        assert!(
            saw_valid_url,
            "corpus must exercise accepted absolute HTTP(S) URLs"
        );
        assert!(
            saw_valid_redirect,
            "corpus must exercise accepted redirects"
        );
    }
}

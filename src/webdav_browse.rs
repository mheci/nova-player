//! UI-free WebDAV directory browsing over PROPFIND.
//!
//! A validated `webdav://`/`webdavs://` URL is mapped to `http(s)://` by
//! [`net_webdav`] and stripped of userinfo; credentials go only into a Basic
//! `Authorization` header. Every href returned by a server is resolved against
//! the share URL and kept on the same origin, so a response cannot redirect
//! browsing (or playback) to another host. Bodies are bounded, parsed with
//! `roxmltree` (DTD/external entities disabled) and returned as sorted entries.
//! [`WebDavTransport`] is the only I/O seam, so all logic is testable with
//! canned responses. There is no UI here: callers decide what to do with the
//! entries and their URLs.

use std::fmt;
use std::io::Read;
use std::time::{Duration, Instant};

use roxmltree::{Document, Node};

use crate::net_webdav::{NetScheme, NetUrl};

const DAV_NS: &str = "DAV:";
const MAX_BODY: usize = 512 * 1024;
const MAX_URL_LEN: usize = 8192;
const MAX_HREF_LEN: usize = 4096;
const MAX_ENTRIES: usize = 2_000;
const MAX_XML_DEPTH: usize = 32;
const MAX_XML_ELEMENTS: usize = 10_000;
const MAX_HEADERS: usize = 64;
const MAX_HEADER_LEN: usize = 4096;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_DISPLAY_LEN: usize = 256;
const MAX_TEXT_LEN: usize = 512;
const MAX_USERNAME_LEN: usize = 256;
const MAX_PASSWORD_LEN: usize = 4096;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(5);

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Default upper bound on entries returned by one directory listing.
pub const DEFAULT_MAX_ENTRIES: usize = 2_000;
/// Default upper bound on nested directories entered through [`WebDavBrowser`].
pub const DEFAULT_MAX_DEPTH: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebDavErrorKind {
    InvalidUrl,
    InvalidRequest,
    Transport,
    Timeout,
    Protocol,
    Unauthorized,
    MalformedResponse,
    TooLarge,
    Depth,
}

/// Errors carry only static text; URLs, credentials and server content are never echoed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebDavError {
    pub kind: WebDavErrorKind,
    pub message: &'static str,
}

impl WebDavError {
    fn new(kind: WebDavErrorKind, message: &'static str) -> Self {
        Self { kind, message }
    }
}

impl fmt::Display for WebDavError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for WebDavError {}

fn invalid_url() -> WebDavError {
    WebDavError::new(
        WebDavErrorKind::InvalidUrl,
        "WebDAV URL is unsafe or leaves the share",
    )
}

fn invalid_request() -> WebDavError {
    WebDavError::new(
        WebDavErrorKind::InvalidRequest,
        "invalid WebDAV browse request",
    )
}

fn protocol(message: &'static str) -> WebDavError {
    WebDavError::new(WebDavErrorKind::Protocol, message)
}

fn malformed(message: &'static str) -> WebDavError {
    WebDavError::new(WebDavErrorKind::MalformedResponse, message)
}

fn too_large(message: &'static str) -> WebDavError {
    WebDavError::new(WebDavErrorKind::TooLarge, message)
}

/// Strip userinfo, path and query before any URL reaches a log or `Debug`.
fn redacted_http_url(url: &str) -> String {
    match split_origin(url) {
        Some((scheme, host, port)) => format!("{scheme}://{host}:{port}/…"),
        None => "<invalid WebDAV URL>".to_owned(),
    }
}

/// Normalized origin of a clean `http(s)` URL. Userinfo is rejected outright.
fn split_origin(url: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port_text) = if let Some(inner) = authority.strip_prefix('[') {
        let end = inner.find(']')?;
        let host = format!("[{}]", &inner[..end]);
        let tail = &inner[end + 1..];
        let port = if tail.is_empty() {
            None
        } else {
            Some(tail.strip_prefix(':')?)
        };
        (host, port)
    } else {
        if authority.matches(':').count() > 1 || authority.contains(['[', ']']) {
            return None;
        }
        match authority.split_once(':') {
            Some((host, port)) => (host.to_owned(), Some(port)),
            None => (authority.to_owned(), None),
        }
    };
    if host.is_empty() {
        return None;
    }
    let port = match port_text {
        Some(text) if !text.is_empty() => text.parse::<u16>().ok()?,
        Some(_) => return None,
        None => {
            if scheme == "https" {
                443
            } else {
                80
            }
        }
    };
    if port == 0 {
        return None;
    }
    Some((scheme, host.to_ascii_lowercase(), port))
}

/// Map a validated WebDAV URL to the HTTP(S) URL the transport actually uses.
/// This is `net_webdav`'s scheme mapping; userinfo is dropped because it is
/// carried by the `Authorization` header instead.
pub fn map_webdav_url(source: &NetUrl) -> Result<String, WebDavError> {
    if !matches!(source.scheme(), NetScheme::Webdav | NetScheme::Webdavs) {
        return Err(invalid_url());
    }
    let mapped = source.to_ffmpeg_url().map_err(|_| invalid_url())?;
    let (scheme, rest) = mapped.split_once("://").ok_or_else(invalid_url)?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let hostport = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let suffix = &rest[authority_end..];
    let suffix = if suffix.is_empty() { "/" } else { suffix };
    let clean = format!("{scheme}://{hostport}{suffix}");
    if clean.len() > MAX_URL_LEN {
        return Err(invalid_url());
    }
    let (scheme, host, port) = split_origin(&clean).ok_or_else(invalid_url)?;
    Ok(format!("{scheme}://{host}:{port}{suffix}"))
}

/// Decode percent escapes into bytes. Input has already been URL-validated.
fn percent_decode(text: &str) -> Result<Vec<u8>, WebDavError> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = *bytes.get(index + 1).ok_or_else(invalid_url)? as char;
            let low = *bytes.get(index + 2).ok_or_else(invalid_url)? as char;
            let high = high.to_digit(16).ok_or_else(invalid_url)?;
            let low = low.to_digit(16).ok_or_else(invalid_url)?;
            decoded.push(((high << 4) | low) as u8);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    Ok(decoded)
}

fn decode_utf8(text: &str) -> Result<String, WebDavError> {
    let decoded = percent_decode(text)?;
    String::from_utf8(decoded).map_err(|_| invalid_url())
}

/// Decode an href path for validation only: encoded separators, controls and
/// parent traversal are rejected. The URL itself keeps its percent escapes.
fn validate_path(path: &str) -> Result<String, WebDavError> {
    // An encoded separator could hide a traversal from segment normalization.
    if path.to_ascii_lowercase().contains("%2f") {
        return Err(invalid_url());
    }
    let decoded = decode_utf8(path)?;
    if decoded
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte == b'\\')
    {
        return Err(invalid_url());
    }
    if decoded.split('/').any(|segment| segment == "..") {
        return Err(invalid_url());
    }
    Ok(decoded)
}

/// Resolve a server href against `base`, keeping the result on the same origin.
/// Protocol-relative URLs, userinfo, queries, fragments and parent traversal
/// are rejected; percent escapes are preserved in the resulting URL.
pub fn resolve_href(base: &str, href: &str) -> Result<String, WebDavError> {
    let reject = || invalid_url();
    if href.is_empty()
        || href.len() > MAX_HREF_LEN
        || href.starts_with("//")
        || href.chars().any(|ch| ch.is_control() || ch.is_whitespace())
        || href.contains(['?', '#'])
    {
        return Err(reject());
    }
    let (base_scheme, base_host, base_port) = split_origin(base).ok_or_else(reject)?;

    let (scheme, host, port, path): (String, String, u16, String) = if let Some((scheme, rest)) =
        href.split_once("://")
    {
        let authority = rest.split('/').next().unwrap_or_default();
        let path = &rest[authority.len()..];
        let absolute = format!("{scheme}://{authority}/");
        let (other_scheme, other_host, other_port) = split_origin(&absolute).ok_or_else(reject)?;
        if other_scheme != base_scheme || other_host != base_host || other_port != base_port {
            return Err(reject());
        }
        (other_scheme, other_host, other_port, path.to_owned())
    } else {
        let rest = base.split_once("://").ok_or_else(reject)?.1;
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let base_path = rest[authority.len()..]
            .split(['?', '#'])
            .next()
            .unwrap_or_default();
        let joined = if href.starts_with('/') {
            href.to_owned()
        } else {
            let directory = base_path.rsplit_once('/').map_or("", |(head, _)| head);
            format!("{directory}/{href}")
        };
        (base_scheme, base_host, base_port, joined)
    };

    validate_path(&path)?;
    let mut segments = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => return Err(reject()),
            _ => segments.push(segment),
        }
    }
    let mut normalized = String::from("/");
    normalized.push_str(&segments.join("/"));
    if path.ends_with('/') && !normalized.ends_with('/') {
        normalized.push('/');
    }
    let resolved = format!("{scheme}://{host}:{port}{normalized}");
    if resolved.len() > MAX_URL_LEN || split_origin(&resolved).is_none() {
        return Err(reject());
    }
    Ok(resolved)
}

fn base64_encode(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        encoded.push(BASE64[(first >> 2) as usize] as char);
        encoded.push(BASE64[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        encoded.push(if chunk.len() > 1 {
            BASE64[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char
        } else {
            '='
        });
        encoded.push(if chunk.len() > 2 {
            BASE64[(third & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    encoded
}

/// A username and secret for HTTP Basic auth. Debug and Display never print either.
#[derive(Clone, PartialEq, Eq)]
pub struct BasicCredentials {
    username: String,
    password: String,
}

impl BasicCredentials {
    pub fn new(
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Result<Self, WebDavError> {
        let username = username.into();
        let password = password.into();
        let invalid_credential = || {
            WebDavError::new(
                WebDavErrorKind::InvalidRequest,
                "invalid WebDAV credentials",
            )
        };
        if username.is_empty()
            || username.len() > MAX_USERNAME_LEN
            || username.contains(':')
            || username.chars().any(|ch| ch.is_control())
            || password.len() > MAX_PASSWORD_LEN
            || password.chars().any(|ch| ch.is_control())
        {
            return Err(invalid_credential());
        }
        Ok(Self { username, password })
    }

    /// Extract and percent-decode credentials from a WebDAV URL's userinfo.
    pub fn from_url(url: &NetUrl) -> Result<Option<Self>, WebDavError> {
        if !url.has_credentials() {
            return Ok(None);
        }
        let mapped = url.to_ffmpeg_url().map_err(|_| invalid_url())?;
        let rest = mapped.split_once("://").ok_or_else(invalid_url)?.1;
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let info = authority.rsplit_once('@').ok_or_else(invalid_url)?.0;
        let (username, password) = info.split_once(':').unwrap_or((info, ""));
        Self::new(decode_utf8(username)?, decode_utf8(password)?).map(Some)
    }

    fn header_value(&self) -> String {
        let mut pair = String::with_capacity(self.username.len() + self.password.len() + 1);
        pair.push_str(&self.username);
        pair.push(':');
        pair.push_str(&self.password);
        format!("Basic {}", base64_encode(pair.as_bytes()))
    }
}

impl fmt::Debug for BasicCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BasicCredentials")
            .field("username", &"<redacted>")
            .field("password", &"<redacted>")
            .finish()
    }
}

impl fmt::Display for BasicCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BasicCredentials(<redacted>)")
    }
}

/// One PROPFIND request. `Debug` hides both the URL and the auth header.
#[derive(Clone, PartialEq, Eq)]
pub struct PropFindRequest {
    pub url: String,
    pub depth: u8,
    pub body: String,
    pub authorization: Option<String>,
}

impl fmt::Debug for PropFindRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PropFindRequest")
            .field("url", &redacted_http_url(&self.url))
            .field("depth", &self.depth)
            .field("body_bytes", &self.body.len())
            .field(
                "authorization",
                &self.authorization.as_ref().map(|_| "Basic <redacted>"),
            )
            .finish()
    }
}

/// One unredirected PROPFIND response. Header values are hidden in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct PropFindResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl fmt::Debug for PropFindResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PropFindResponse")
            .field("status", &self.status)
            .field(
                "header_names",
                &self
                    .headers
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>(),
            )
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

/// The only I/O seam. Implementations must refuse redirects and proxies, use
/// identity encoding, honour `deadline` and bound the body they read.
pub trait WebDavTransport {
    fn propfind(
        &self,
        request: &PropFindRequest,
        deadline: Instant,
    ) -> Result<PropFindResponse, WebDavError>;
}

/// Build the fixed XML body asking for the properties a browser needs.
pub fn propfind_body() -> &'static str {
    concat!(
        r#"<?xml version="1.0" encoding="utf-8"?>"#,
        r#"<d:propfind xmlns:d="DAV:"><d:prop>"#,
        r#"<d:displayname/>"#,
        r#"<d:getcontentlength/>"#,
        r#"<d:getlastmodified/>"#,
        r#"<d:resourcetype/>"#,
        r#"<d:getcontenttype/>"#,
        r#"</d:prop></d:propfind>"#
    )
}

/// Build one PROPFIND request for a clean `http(s)` URL. Depth is limited to
/// 0 (the entry itself) or 1 (its children).
pub fn build_propfind_request_url(
    url: &str,
    depth: u8,
    credentials: Option<&BasicCredentials>,
) -> Result<PropFindRequest, WebDavError> {
    if depth > 1
        || url.len() > MAX_URL_LEN
        || url.chars().any(|ch| ch.is_control() || ch.is_whitespace())
        || split_origin(url).is_none()
    {
        return Err(invalid_request());
    }
    Ok(PropFindRequest {
        url: url.to_owned(),
        depth,
        body: propfind_body().to_owned(),
        authorization: credentials.map(BasicCredentials::header_value),
    })
}

/// Build a Depth-1 PROPFIND request from a validated WebDAV URL, mapping it to
/// HTTP(S) through [`net_webdav`].
pub fn build_propfind_request(
    source: &NetUrl,
    credentials: Option<&BasicCredentials>,
) -> Result<PropFindRequest, WebDavError> {
    let url = map_webdav_url(source)?;
    build_propfind_request_url(&url, 1, credentials)
}

fn is_named(node: Node<'_, '_>, name: &str) -> bool {
    node.is_element() && node.tag_name().name() == name
}

/// Some WebDAV servers omit namespace declarations; accept those fields too.
fn is_named_or_unqualified(node: Node<'_, '_>, name: &str, expected: &str) -> bool {
    let namespace = node.tag_name().namespace();
    is_named(node, name) && (namespace == Some(expected) || namespace.is_none())
}

fn text_of(node: Node<'_, '_>) -> String {
    node.children()
        .filter(|child| child.is_text())
        .filter_map(|child| child.text())
        .collect()
}

fn child_text(node: Node<'_, '_>, name: &str) -> Option<String> {
    node.children()
        .find(|child| is_named_or_unqualified(*child, name, DAV_NS))
        .map(text_of)
}

/// XML is always parsed with DTDs disabled and a node cap.
fn parse_xml<'a>(xml: &'a str, message: &'static str) -> Result<Document<'a>, WebDavError> {
    Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            allow_dtd: false,
            nodes_limit: MAX_XML_ELEMENTS as u32,
        },
    )
    .map_err(|_| malformed(message))
}

/// One entry in a WebDAV directory. `Debug` redacts the URL.
#[derive(Clone, PartialEq, Eq)]
pub struct WebDavEntry {
    pub href: String,
    pub display_name: String,
    pub is_collection: bool,
    pub size: Option<u64>,
    pub modified: Option<String>,
    pub content_type: Option<String>,
}

impl fmt::Debug for WebDavEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebDavEntry")
            .field("href", &redacted_http_url(&self.href))
            .field("display_name", &self.display_name)
            .field("is_collection", &self.is_collection)
            .field("size", &self.size)
            .field("modified", &self.modified)
            .field("content_type", &self.content_type)
            .finish()
    }
}

fn check_xml_bounds(root: Node<'_, '_>) -> Result<(), WebDavError> {
    let mut stack = vec![(root, 1usize)];
    let mut elements = 0;
    while let Some((node, depth)) = stack.pop() {
        if !node.is_element() {
            continue;
        }
        elements += 1;
        if depth > MAX_XML_DEPTH || elements > MAX_XML_ELEMENTS {
            return Err(malformed(
                "WebDAV XML nesting or element count is too large",
            ));
        }
        for child in node.children().filter(|child| child.is_element()) {
            stack.push((child, depth + 1));
        }
    }
    Ok(())
}

fn sanitize_prop(text: &str, limit: usize) -> Option<String> {
    let collapsed = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let bounded: String = collapsed.chars().take(limit).collect();
    (!bounded.is_empty()).then_some(bounded)
}

fn parse_size(text: &str) -> Result<Option<u64>, WebDavError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed
        .parse::<u64>()
        .map(Some)
        .map_err(|_| malformed("WebDAV content length is malformed"))
}

/// Deterministically order collections before files, then by case-insensitive
/// name, then by URL so ties are stable regardless of server order.
pub fn sort_entries(entries: &mut [WebDavEntry]) {
    entries.sort_by(|left, right| {
        left.is_collection
            .cmp(&right.is_collection)
            .reverse()
            .then_with(|| {
                left.display_name
                    .to_lowercase()
                    .cmp(&right.display_name.to_lowercase())
            })
            .then_with(|| left.href.cmp(&right.href))
    });
}

/// Parse one `multistatus` document into sorted entries. Hrefs are resolved
/// against `base_url` and confined to its origin.
pub fn parse_multistatus(xml: &str, base_url: &str) -> Result<Vec<WebDavEntry>, WebDavError> {
    if xml.is_empty() || xml.len() > MAX_BODY {
        return Err(too_large("WebDAV multistatus is empty or too large"));
    }
    if split_origin(base_url).is_none() {
        return Err(invalid_url());
    }
    let document = parse_xml(xml, "WebDAV multistatus is malformed or too complex")?;
    let root = document.root_element();
    if !is_named_or_unqualified(root, "multistatus", DAV_NS) {
        return Err(malformed("WebDAV response has no multistatus root"));
    }
    check_xml_bounds(root)?;

    let mut entries = Vec::new();
    for node in root
        .children()
        .filter(|child| is_named_or_unqualified(*child, "response", DAV_NS))
    {
        if entries.len() >= MAX_ENTRIES {
            return Err(too_large("WebDAV response has too many entries"));
        }
        let raw_href = child_text(node, "href").unwrap_or_default();
        let href = resolve_href(base_url, raw_href.trim())?;

        let mut displayname = None;
        let mut size = None;
        let mut modified = None;
        let mut content_type = None;
        let mut is_collection = false;
        for propstat in node
            .children()
            .filter(|child| is_named_or_unqualified(*child, "propstat", DAV_NS))
        {
            let status = child_text(propstat, "status").unwrap_or_default();
            if !status.is_empty() && !status.contains(" 200 ") {
                continue;
            }
            let Some(prop) = propstat
                .children()
                .find(|child| is_named_or_unqualified(*child, "prop", DAV_NS))
            else {
                continue;
            };
            for child in prop.children().filter(|child| child.is_element()) {
                if is_named_or_unqualified(child, "displayname", DAV_NS) {
                    displayname = sanitize_prop(&text_of(child), MAX_DISPLAY_LEN);
                } else if is_named_or_unqualified(child, "getcontentlength", DAV_NS) {
                    size = parse_size(&text_of(child))?;
                } else if is_named_or_unqualified(child, "getlastmodified", DAV_NS) {
                    modified = sanitize_prop(&text_of(child), MAX_TEXT_LEN);
                } else if is_named_or_unqualified(child, "getcontenttype", DAV_NS) {
                    content_type = sanitize_prop(&text_of(child), MAX_TEXT_LEN);
                } else if is_named_or_unqualified(child, "resourcetype", DAV_NS) {
                    is_collection |= child
                        .children()
                        .any(|inner| is_named_or_unqualified(inner, "collection", DAV_NS));
                }
            }
        }

        let leaf = href
            .trim_end_matches('/')
            .rsplit('/')
            .find(|segment| !segment.is_empty())
            .unwrap_or_default();
        let fallback = validate_path(leaf).unwrap_or_default();
        let display_name = displayname
            .or_else(|| sanitize_prop(&fallback, MAX_DISPLAY_LEN))
            .unwrap_or_default();
        entries.push(WebDavEntry {
            href,
            display_name,
            is_collection,
            size,
            modified,
            content_type,
        });
    }
    sort_entries(&mut entries);
    Ok(entries)
}

/// Validate a PROPFIND response and return its body as UTF-8 text.
pub fn check_propfind_response(
    response: PropFindResponse,
    deadline: Instant,
) -> Result<String, WebDavError> {
    let timed_out = || WebDavError::new(WebDavErrorKind::Timeout, "WebDAV browse timed out");
    if Instant::now() >= deadline {
        return Err(timed_out());
    }
    if response.status == 401 {
        return Err(WebDavError::new(
            WebDavErrorKind::Unauthorized,
            "WebDAV authentication was rejected",
        ));
    }
    if (300..400).contains(&response.status) {
        return Err(protocol("WebDAV browse refused a redirect"));
    }
    if !(200..300).contains(&response.status) {
        return Err(protocol("WebDAV browse response was not successful"));
    }
    if response.headers.len() > MAX_HEADERS {
        return Err(protocol("WebDAV browse response headers are too large"));
    }
    let mut total = 0;
    let mut xml_type = false;
    for (name, value) in &response.headers {
        total += name.len() + value.len();
        if total > MAX_HEADER_BYTES || name.len() > MAX_HEADER_LEN || value.len() > MAX_HEADER_LEN {
            return Err(protocol("WebDAV browse response headers are too large"));
        }
        match name.to_ascii_lowercase().as_str() {
            "content-type" => {
                let media = value.split(';').next().unwrap_or_default().trim();
                xml_type = media.eq_ignore_ascii_case("text/xml")
                    || media.eq_ignore_ascii_case("application/xml")
                    || media.to_ascii_lowercase().ends_with("+xml");
            }
            "content-encoding" if !value.trim().eq_ignore_ascii_case("identity") => {
                return Err(protocol(
                    "WebDAV browse response must use identity encoding",
                ));
            }
            "content-length"
                if value
                    .trim()
                    .parse::<usize>()
                    .is_ok_and(|len| len > MAX_BODY) =>
            {
                return Err(too_large("WebDAV response is too large"));
            }
            _ => {}
        }
    }
    if !xml_type {
        return Err(protocol("WebDAV browse response is not XML"));
    }
    if response.body.len() > MAX_BODY {
        return Err(too_large("WebDAV response is too large"));
    }
    std::str::from_utf8(&response.body)
        .map(str::to_owned)
        .map_err(|_| malformed("WebDAV response is not UTF-8"))
}

/// Bounds for one browser. Exceeding a bound is an error, never a truncation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowseLimits {
    pub max_entries: usize,
    pub max_depth: usize,
}

impl Default for BrowseLimits {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
            max_depth: DEFAULT_MAX_DEPTH,
        }
    }
}

/// A bounded WebDAV browser. `Debug` hides the URL and credentials.
pub struct WebDavBrowser<T: WebDavTransport> {
    root: String,
    credentials: Option<BasicCredentials>,
    transport: T,
    limits: BrowseLimits,
    path: Vec<String>,
}

impl<T: WebDavTransport> fmt::Debug for WebDavBrowser<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebDavBrowser")
            .field("root", &redacted_http_url(&self.root))
            .field("has_credentials", &self.credentials.is_some())
            .field("depth", &self.path.len())
            .finish()
    }
}

impl<T: WebDavTransport> WebDavBrowser<T> {
    pub fn new(
        root: &NetUrl,
        credentials: Option<BasicCredentials>,
        transport: T,
    ) -> Result<Self, WebDavError> {
        let url = map_webdav_url(root)?;
        let credentials = match credentials {
            Some(credentials) => Some(credentials),
            None => BasicCredentials::from_url(root)?,
        };
        Ok(Self {
            root: url,
            credentials,
            transport,
            limits: BrowseLimits::default(),
            path: Vec::new(),
        })
    }

    pub fn with_limits(mut self, limits: BrowseLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn current(&self) -> &str {
        self.path.last().map_or(self.root.as_str(), String::as_str)
    }

    pub fn path(&self) -> &[String] {
        &self.path
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// Forget the navigation stack before starting at the share root.
    pub fn reset(&mut self) {
        self.path.clear();
    }

    /// List the current directory (the root before any `enter`).
    pub fn list(&self) -> Result<Vec<WebDavEntry>, WebDavError> {
        self.list_url(self.current())
    }

    /// List a child directory by absolute href or href relative to the current
    /// directory without changing navigation state.
    pub fn list_href(&self, href: &str) -> Result<Vec<WebDavEntry>, WebDavError> {
        let url = if href.is_empty() {
            self.current().to_owned()
        } else {
            resolve_href(self.current(), href)?
        };
        self.list_url(&url)
    }

    /// Enter a collection, enforcing the depth bound.
    pub fn enter(&mut self, entry: &WebDavEntry) -> Result<(), WebDavError> {
        if !entry.is_collection {
            return Err(protocol("WebDAV entry is not a collection"));
        }
        if self.path.len() >= self.limits.max_depth {
            return Err(WebDavError::new(
                WebDavErrorKind::Depth,
                "maximum WebDAV browse depth exceeded",
            ));
        }
        let href = resolve_href(&self.root, &entry.href)?;
        self.path.push(href);
        Ok(())
    }

    /// Leave the current directory.
    pub fn go_up(&mut self) -> Option<String> {
        self.path.pop()
    }

    fn list_url(&self, url: &str) -> Result<Vec<WebDavEntry>, WebDavError> {
        let deadline = Instant::now() + TOTAL_TIMEOUT;
        let request = build_propfind_request_url(url, 1, self.credentials.as_ref())?;
        let response = self.transport.propfind(&request, deadline)?;
        let entries = parse_multistatus(&check_propfind_response(response, deadline)?, url)?;
        if entries.len() > self.limits.max_entries {
            return Err(too_large("WebDAV directory has too many entries"));
        }
        Ok(entries)
    }
}

/// The real PROPFIND transport. No redirects, proxies or compressed bodies.
#[derive(Debug, Default)]
pub struct UreqWebDavTransport;

impl WebDavTransport for UreqWebDavTransport {
    fn propfind(
        &self,
        request: &PropFindRequest,
        deadline: Instant,
    ) -> Result<PropFindResponse, WebDavError> {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or_else(|| WebDavError::new(WebDavErrorKind::Timeout, "WebDAV browse timed out"))?;
        let config = ureq::config::Config::builder()
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(remaining))
            .max_redirects(0)
            .max_redirects_will_error(true)
            .http_status_as_error(false)
            .proxy(None)
            .accept_encoding("identity")
            .build();
        let agent = ureq::Agent::new_with_config(config);
        let depth = request.depth.to_string();
        let method = ureq::http::Method::from_bytes(b"PROPFIND").expect("valid method");
        let mut builder = ureq::http::Request::builder()
            .method(method)
            .uri(request.url.as_str())
            .header("Depth", depth.as_str())
            .header("Content-Type", "application/xml; charset=utf-8");
        if let Some(auth) = &request.authorization {
            builder = builder.header("Authorization", auth.as_str());
        }
        let http_request = builder
            .body(request.body.as_str())
            .map_err(|_| invalid_request())?;
        let mut response = agent.run(http_request).map_err(map_ureq_error)?;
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
        let mut body = Vec::new();
        let mut buffer = [0u8; 8192];
        let mut reader = response.body_mut().as_reader();
        while body.len() <= MAX_BODY {
            if Instant::now() >= deadline {
                return Err(WebDavError::new(
                    WebDavErrorKind::Timeout,
                    "WebDAV browse timed out",
                ));
            }
            let room = (MAX_BODY + 1 - body.len()).min(buffer.len());
            match reader.read(&mut buffer[..room]) {
                Ok(0) => break,
                Ok(count) => body.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    return Err(WebDavError::new(
                        WebDavErrorKind::Transport,
                        "could not read the WebDAV response",
                    ))
                }
            }
        }
        Ok(PropFindResponse {
            status,
            headers,
            body,
        })
    }
}

fn map_ureq_error(error: ureq::Error) -> WebDavError {
    match error {
        ureq::Error::Timeout(_) => {
            WebDavError::new(WebDavErrorKind::Timeout, "WebDAV browse timed out")
        }
        ureq::Error::TooManyRedirects | ureq::Error::LargeResponseHeader(..) => WebDavError::new(
            WebDavErrorKind::Protocol,
            "WebDAV browse refused a redirect or oversized headers",
        ),
        ureq::Error::BadUri(_) => invalid_url(),
        _ => WebDavError::new(
            WebDavErrorKind::Transport,
            "could not browse the WebDAV share",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const BASE: &str = "http://dav.test:80/share/";

    fn multistatus(inner: &str) -> String {
        format!(r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">{inner}</D:multistatus>"#)
    }

    fn dav_response(href: &str, props: &str) -> String {
        format!(
            concat!(
                r#"<D:response><D:href>{href}</D:href><D:propstat>"#,
                r#"<D:prop>{props}</D:prop>"#,
                r#"<D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"#
            ),
            href = href,
            props = props
        )
    }

    fn ok_response(body: &str) -> PropFindResponse {
        PropFindResponse {
            status: 207,
            headers: vec![(
                "content-type".into(),
                "application/xml; charset=utf-8".into(),
            )],
            body: body.as_bytes().to_vec(),
        }
    }

    #[derive(Default)]
    struct FakeTransport {
        body: RefCell<String>,
        status: u16,
        requests: RefCell<Vec<PropFindRequest>>,
    }

    impl FakeTransport {
        fn new(body: &str) -> Self {
            Self {
                body: RefCell::new(body.to_owned()),
                status: 207,
                requests: RefCell::new(Vec::new()),
            }
        }
    }

    impl WebDavTransport for FakeTransport {
        fn propfind(
            &self,
            request: &PropFindRequest,
            _deadline: Instant,
        ) -> Result<PropFindResponse, WebDavError> {
            self.requests.borrow_mut().push(request.clone());
            let mut response = ok_response(&self.body.borrow());
            response.status = self.status;
            Ok(response)
        }
    }

    #[test]
    fn request_maps_webdav_scheme_and_never_logs_credentials() {
        let url = NetUrl::parse("webdavs://alice:s3cr3t@dav.test:443/share/").unwrap();
        let credentials = BasicCredentials::from_url(&url).unwrap().unwrap();
        let request = build_propfind_request(&url, Some(&credentials)).unwrap();
        assert_eq!(request.url, "https://dav.test:443/share/");
        assert_eq!(request.depth, 1);
        for property in [
            "displayname",
            "getcontentlength",
            "getlastmodified",
            "resourcetype",
            "getcontenttype",
        ] {
            assert!(request.body.contains(property), "missing {property}");
        }
        let auth = request.authorization.as_deref().unwrap();
        assert_eq!(auth, "Basic YWxpY2U6czNjcjN0");
        assert_eq!(
            auth.len(),
            "Basic ".len() + base64_encode(b"alice:s3cr3t").len()
        );
        for shown in [
            format!("{request:?}"),
            format!("{credentials:?}"),
            format!("{credentials}"),
        ] {
            assert!(!shown.contains("s3cr3t"), "{shown}");
            assert!(!shown.contains("alice"), "{shown}");
        }
        assert!(!format!("{request:?}").contains(&auth[6..]));
        assert_eq!(
            build_propfind_request(&NetUrl::parse("webdav://dav.test/share/").unwrap(), None)
                .unwrap()
                .url,
            "http://dav.test:80/share/"
        );
        assert!(map_webdav_url(&NetUrl::parse("ftp://dav.test/a.mp4").unwrap()).is_err());
        assert!(build_propfind_request_url(BASE, 2, None).is_err());
    }

    #[test]
    fn root_listing_sorts_collections_first_and_reads_properties() {
        let xml = multistatus(&format!(
            "{}{}{}",
            dav_response(
                "/share/",
                "<D:resourcetype><D:collection/></D:resourcetype><D:displayname>share</D:displayname>"
            ),
            dav_response(
                "/share/z.mp4",
                "<D:getcontentlength>42</D:getcontentlength><D:getcontenttype>video/mp4</D:getcontenttype><D:getlastmodified>Tue, 01 Jan 2030 00:00:00 GMT</D:getlastmodified>"
            ),
            dav_response("/share/a.mp4", "<D:getcontentlength>7</D:getcontentlength>")
        ));
        let entries = parse_multistatus(&xml, BASE).unwrap();
        assert_eq!(entries.len(), 3);
        assert!(entries[0].is_collection);
        assert_eq!(entries[0].display_name, "share");
        assert_eq!(entries[1].display_name, "a.mp4");
        assert_eq!(entries[1].size, Some(7));
        assert_eq!(entries[2].display_name, "z.mp4");
        assert_eq!(entries[2].size, Some(42));
        assert_eq!(entries[2].content_type.as_deref(), Some("video/mp4"));
        assert_eq!(
            entries[2].modified.as_deref(),
            Some("Tue, 01 Jan 2030 00:00:00 GMT")
        );
        assert_eq!(entries[2].href, "http://dav.test:80/share/z.mp4");
        assert!(!format!("{:?}", entries[2]).contains("/share/z.mp4"));
    }

    #[test]
    fn nested_relative_hrefs_are_resolved_and_percent_decoded() {
        let base = "http://dav.test:80/share/sub/";
        let xml = multistatus(&format!(
            "{}{}",
            dav_response("deep/", "<D:resourcetype><D:collection/></D:resourcetype>"),
            dav_response("my%20clip.mp4", "")
        ));
        let entries = parse_multistatus(&xml, base).unwrap();
        assert_eq!(entries[0].href, "http://dav.test:80/share/sub/deep/");
        assert_eq!(
            entries[1].href,
            "http://dav.test:80/share/sub/my%20clip.mp4"
        );
        assert_eq!(entries[1].display_name, "my clip.mp4");
    }

    #[test]
    fn unqualified_xml_is_accepted_like_namespaced_xml() {
        let xml = concat!(
            r#"<?xml version="1.0"?><multistatus xmlns="DAV:">"#,
            r#"<response><href>/share/plain.mp4</href><propstat>"#,
            r#"<prop><displayname>plain.mp4</displayname></prop>"#,
            r#"<status>HTTP/1.1 200 OK</status></propstat></response></multistatus>"#
        );
        let entries = parse_multistatus(xml, BASE).unwrap();
        assert_eq!(entries[0].display_name, "plain.mp4");
    }

    #[test]
    fn malformed_xml_and_entities_are_rejected() {
        assert_eq!(
            parse_multistatus("not xml", BASE).unwrap_err().kind,
            WebDavErrorKind::MalformedResponse
        );
        assert_eq!(
            parse_multistatus("<other/>", BASE).unwrap_err().kind,
            WebDavErrorKind::MalformedResponse
        );
        let xxe = format!(
            r#"<!DOCTYPE D:multistatus [<!ENTITY x SYSTEM "file:///etc/passwd">]>{body}"#,
            body = multistatus("")
        );
        assert_eq!(
            parse_multistatus(&xxe, BASE).unwrap_err().kind,
            WebDavErrorKind::MalformedResponse
        );
    }

    #[test]
    fn cross_origin_and_traversal_hrefs_are_rejected() {
        for href in [
            "http://evil.test/share/a.mp4",
            "http://dav.test:81/share/a.mp4",
            "//evil.test/share/a.mp4",
            "/share/../../etc/passwd",
            "/share/%2e%2e/%2e%2e/etc/passwd",
            "/share/%2Fetc/passwd",
            "http://user:pw@dav.test:80/share/a.mp4",
        ] {
            let xml = multistatus(&dav_response(href, ""));
            assert_eq!(
                parse_multistatus(&xml, BASE).unwrap_err().kind,
                WebDavErrorKind::InvalidUrl,
                "{href}"
            );
        }
    }

    #[test]
    fn oversized_and_unauthorized_responses_are_rejected() {
        let mut response = ok_response("x");
        response.body = vec![b'x'; MAX_BODY + 1];
        assert_eq!(
            check_propfind_response(response, Instant::now() + TOTAL_TIMEOUT)
                .unwrap_err()
                .kind,
            WebDavErrorKind::TooLarge
        );

        let mut response = ok_response("x");
        response.status = 401;
        assert_eq!(
            check_propfind_response(response, Instant::now() + TOTAL_TIMEOUT)
                .unwrap_err()
                .kind,
            WebDavErrorKind::Unauthorized
        );

        let mut response = ok_response("x");
        response.status = 302;
        assert_eq!(
            check_propfind_response(response, Instant::now() + TOTAL_TIMEOUT)
                .unwrap_err()
                .kind,
            WebDavErrorKind::Protocol
        );
    }

    #[test]
    fn browser_lists_and_enters_directories_without_network() {
        let xml = multistatus(&format!(
            "{}{}",
            dav_response(
                "/share/movies/",
                "<D:resourcetype><D:collection/></D:resourcetype>"
            ),
            dav_response("/share/readme.txt", "")
        ));
        let transport = FakeTransport::new(&xml);
        let root = NetUrl::parse("webdav://alice:s3cr3t@dav.test/share/").unwrap();
        let mut browser = WebDavBrowser::new(&root, None, transport).unwrap();
        let entries = browser.list().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries[0].is_collection);
        assert_eq!(entries[0].display_name, "movies");
        let sent = browser.transport().requests.borrow()[0].clone();
        assert_eq!(sent.url, "http://dav.test:80/share/");
        assert_eq!(sent.depth, 1);
        assert!(sent.authorization.is_some());

        browser.enter(&entries[0]).unwrap();
        assert_eq!(browser.current(), "http://dav.test:80/share/movies/");
        browser.list().unwrap();
        assert_eq!(browser.transport().requests.borrow().len(), 2);
        assert_eq!(
            browser.go_up().as_deref(),
            Some("http://dav.test:80/share/movies/")
        );
        assert_eq!(browser.current(), "http://dav.test:80/share/");
        assert!(!format!("{browser:?}").contains("s3cr3t"));
        assert!(!format!("{browser:?}").contains("alice"));
    }

    #[test]
    fn depth_and_entry_bounds_are_enforced() {
        let root = NetUrl::parse("webdav://dav.test/share/").unwrap();
        let entry = WebDavEntry {
            href: "http://dav.test:80/share/a/".into(),
            display_name: "a".into(),
            is_collection: true,
            size: None,
            modified: None,
            content_type: None,
        };
        let mut browser = WebDavBrowser::new(&root, None, FakeTransport::default())
            .unwrap()
            .with_limits(BrowseLimits {
                max_entries: 1,
                max_depth: 1,
            });
        browser.enter(&entry).unwrap();
        assert_eq!(
            browser.enter(&entry).unwrap_err().kind,
            WebDavErrorKind::Depth
        );
    }
}

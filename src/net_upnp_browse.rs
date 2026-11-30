//! UI-free UPnP ContentDirectory browsing over SOAP.
//!
//! A device description supplies the ContentDirectory service endpoint; every
//! later URL is resolved against that device's origin and re-validated, so a
//! description cannot redirect browsing (or playback) to another host. SOAP
//! bodies are bounded, parsed with `roxmltree` (DTD/external entities disabled)
//! and turned into sorted pages. [`ContentDirectoryTransport`] is the only I/O
//! seam, so all logic is testable with canned responses. There is no UI here:
//! callers decide what to do with the returned entries and playable URLs.

use std::collections::HashSet;
use std::fmt;
use std::io::Read;
use std::time::{Duration, Instant};

use roxmltree::{Document, Node};

use crate::net_upnp::{self, UpnpError};

const MAX_DESCRIPTION: usize = 256 * 1024;
const MAX_SOAP_BODY: usize = 512 * 1024;
const MAX_DIDL_BODY: usize = 512 * 1024;
const MAX_URL_LEN: usize = 8192;
const MAX_ID_LEN: usize = 512;
const MAX_TEXT_LEN: usize = 512;
const MAX_DISPLAY_LEN: usize = 256;
const MAX_URN_LEN: usize = 256;
const MAX_SORT_LEN: usize = 256;
const MAX_OFFSET: u32 = 100_000;
const MAX_RESOURCES: usize = 8;
const MAX_XML_DEPTH: usize = 32;
const MAX_XML_ELEMENTS: usize = 5_000;
const MAX_HEADERS: usize = 64;
const MAX_HEADER_LEN: usize = 4096;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(5);

const SOAP_NS: &str = "http://schemas.xmlsoap.org/soap/envelope/";
const DIDL_NS: &str = "urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/";
const DC_NS: &str = "http://purl.org/dc/elements/1.1/";
const UPNP_NS: &str = "urn:schemas-upnp-org:metadata-1-0/upnp/";
const DEVICE_NS: &str = "urn:schemas-upnp-org:device-1-0";

/// The UPnP ContentDirectory root object id.
pub const ROOT_ID: &str = "0";
/// Requests ask for this many entries when a caller passes 0 (UPnP's "all").
pub const DEFAULT_PAGE_SIZE: usize = 100;
/// Upper bound for one SOAP Browse request.
pub const MAX_PAGE_SIZE: usize = 500;
pub const DEFAULT_MAX_ENTRIES: usize = 5_000;
pub const DEFAULT_MAX_DEPTH: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowseErrorKind {
    InvalidUrl,
    InvalidDescription,
    InvalidRequest,
    Transport,
    Timeout,
    Protocol,
    MalformedResponse,
    TooLarge,
    Depth,
    Cycle,
}

/// Errors carry only static text; URLs and server content are never echoed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowseError {
    pub kind: BrowseErrorKind,
    pub message: &'static str,
}

impl BrowseError {
    fn new(kind: BrowseErrorKind, message: &'static str) -> Self {
        Self { kind, message }
    }
}

impl From<UpnpError> for BrowseError {
    fn from(error: UpnpError) -> Self {
        match error.kind {
            net_upnp::UpnpErrorKind::InvalidUrl => {
                Self::new(BrowseErrorKind::InvalidUrl, "unsafe UPnP URL")
            }
            net_upnp::UpnpErrorKind::InvalidDescription => Self::new(
                BrowseErrorKind::InvalidDescription,
                "invalid UPnP device description",
            ),
            _ => Self::new(BrowseErrorKind::Protocol, "invalid UPnP discovery data"),
        }
    }
}

impl fmt::Display for BrowseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for BrowseError {}

/// Strip userinfo, path and query before a URL is printed in logs or `Debug`.
fn redacted_url(url: &str) -> String {
    if net_upnp::validate_location(url).is_err() {
        return "<invalid UPnP URL>".to_owned();
    }
    let (scheme, rest) = url.split_once("://").expect("validated URL has a scheme");
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let mut redacted = format!("{scheme}://{host}/…");
    if rest[authority_end..].contains(['?', '#']) {
        redacted.push_str("?<redacted>");
    }
    redacted
}

fn invalid_url() -> BrowseError {
    BrowseError::new(
        BrowseErrorKind::InvalidUrl,
        "UPnP URL is unsafe or leaves the device",
    )
}

fn invalid_description(message: &'static str) -> BrowseError {
    BrowseError::new(BrowseErrorKind::InvalidDescription, message)
}

fn malformed(message: &'static str) -> BrowseError {
    BrowseError::new(BrowseErrorKind::MalformedResponse, message)
}

/// The ContentDirectory service from a device description. URLs are absolute
/// and same-origin with the description; `event_sub_url` is `None` when the
/// device does not support eventing (an empty `eventSubURL` is legal UPnP).
#[derive(Clone, PartialEq, Eq)]
pub struct ContentDirectoryService {
    pub service_type: String,
    pub control_url: String,
    pub event_sub_url: Option<String>,
}

impl fmt::Debug for ContentDirectoryService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContentDirectoryService")
            .field("service_type", &self.service_type)
            .field("control_url", &redacted_url(&self.control_url))
            .field(
                "event_sub_url",
                &self.event_sub_url.as_deref().map(redacted_url),
            )
            .finish()
    }
}

fn is_named(node: Node<'_, '_>, name: &str) -> bool {
    node.is_element() && node.tag_name().name() == name
}

fn is_named_in(node: Node<'_, '_>, name: &str, namespace: &str) -> bool {
    is_named(node, name) && node.tag_name().namespace() == Some(namespace)
}

/// Some servers omit namespace declarations on DIDL fields; accept those too.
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
        .find(|child| is_named(*child, name))
        .map(text_of)
}

/// XML is always parsed with DTDs disabled and a node cap; neither callers nor
/// devices can enable entity expansion or force an unbounded allocation.
fn parse_xml<'a>(xml: &'a str, message: &'static str) -> Result<Document<'a>, BrowseError> {
    Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            allow_dtd: false,
            nodes_limit: MAX_XML_ELEMENTS as u32,
        },
    )
    .map_err(|_| malformed(message))
}

fn default_port(scheme: &str) -> Option<u16> {
    if scheme.eq_ignore_ascii_case("http") {
        Some(80)
    } else if scheme.eq_ignore_ascii_case("https") {
        Some(443)
    } else {
        None
    }
}

/// Split a validated absolute URL into the parts that define same-origin.
fn split_origin(url: &str) -> Option<(&str, &str, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port_text) = if let Some(inner) = authority.strip_prefix('[') {
        let end = inner.find(']')?;
        let tail = &inner[end + 1..];
        let port = if tail.is_empty() {
            None
        } else {
            Some(tail.strip_prefix(':')?)
        };
        (&inner[..end], port)
    } else {
        if authority.matches(':').count() > 1 || authority.contains(['[', ']']) {
            return None;
        }
        match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return None;
    }
    let port = match port_text {
        Some(port) if !port.is_empty() => port.parse().ok()?,
        Some(_) => return None,
        None => default_port(scheme)?,
    };
    Some((scheme, host, port))
}

fn same_origin(left: &str, right: &str) -> bool {
    match (split_origin(left), split_origin(right)) {
        (
            Some((left_scheme, left_host, left_port)),
            Some((right_scheme, right_host, right_port)),
        ) => {
            left_scheme.eq_ignore_ascii_case(right_scheme)
                && left_host
                    .trim_end_matches('.')
                    .eq_ignore_ascii_case(right_host.trim_end_matches('.'))
                && left_port == right_port
        }
        _ => false,
    }
}

/// Resolve a device-supplied URL against `base`, keeping it on the same origin.
/// Protocol-relative URLs and `..` escapes above the root are rejected.
fn resolve_url(base: &str, reference: &str) -> Result<String, BrowseError> {
    if reference.is_empty()
        || reference.len() > MAX_URL_LEN
        || reference.starts_with("//")
        || reference
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(invalid_url());
    }
    if reference.contains("://") {
        net_upnp::validate_location(reference)?;
        if !same_origin(base, reference) {
            return Err(invalid_url());
        }
        return Ok(reference.to_owned());
    }
    let (scheme, _, _) = split_origin(base).ok_or_else(invalid_url)?;
    let rest = base
        .split_once("://")
        .map(|(_, rest)| rest)
        .ok_or_else(invalid_url)?;
    let authority = rest.split(['/', '?', '#']).next().ok_or_else(invalid_url)?;
    let base_path = rest[authority.len()..]
        .split(['?', '#'])
        .next()
        .unwrap_or_default();

    let (path_part, suffix) = match reference.find(['?', '#']) {
        Some(index) => reference.split_at(index),
        None => (reference, ""),
    };
    let joined = if path_part.starts_with('/') {
        path_part.to_owned()
    } else {
        let directory = base_path
            .rsplit_once('/')
            .map_or("", |(directory, _)| directory);
        format!("{directory}/{path_part}")
    };
    let mut segments: Vec<&str> = Vec::new();
    for segment in joined.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if segments.pop().is_none() {
                    return Err(invalid_url());
                }
            }
            _ => segments.push(segment),
        }
    }
    let mut path = String::new();
    if joined.starts_with('/') {
        path.push('/');
    }
    path.push_str(&segments.join("/"));
    if path_part.ends_with('/') && !path.ends_with('/') {
        path.push('/');
    }
    let resolved = format!("{scheme}://{authority}{path}{suffix}");
    net_upnp::validate_location(&resolved)?;
    if !same_origin(base, &resolved) {
        return Err(invalid_url());
    }
    Ok(resolved)
}

fn validate_service_type(service_type: &str) -> Result<(), BrowseError> {
    let invalid = || {
        BrowseError::new(
            BrowseErrorKind::InvalidDescription,
            "device has no usable ContentDirectory service",
        )
    };
    if service_type.is_empty() || service_type.len() > MAX_URN_LEN {
        return Err(invalid());
    }
    let mut parts = service_type.split(':');
    let valid = matches!(parts.next(), Some("urn"))
        && parts.next().is_some_and(|vendor| !vendor.is_empty())
        && parts.next() == Some("service")
        && parts.next() == Some("ContentDirectory")
        && parts
            .next()
            .and_then(|version| version.parse::<u8>().ok())
            .is_some_and(|version| version > 0)
        && parts.next().is_none();
    if valid {
        Ok(())
    } else {
        Err(invalid())
    }
}

/// Find the ContentDirectory service in a device-description document and
/// resolve its URLs against `description_url` (or a same-origin `URLBase`).
pub fn parse_content_directory(
    xml: &str,
    description_url: &str,
) -> Result<ContentDirectoryService, BrowseError> {
    net_upnp::validate_location(description_url)?;
    if xml.is_empty() || xml.len() > MAX_DESCRIPTION {
        return Err(invalid_description(
            "UPnP device description is empty or too large",
        ));
    }
    let document = parse_xml(xml, "UPnP device description is malformed or too complex")?;
    let root = document.root_element();
    if !is_named(root, "root")
        || root
            .tag_name()
            .namespace()
            .is_some_and(|namespace| namespace != DEVICE_NS)
    {
        return Err(invalid_description("invalid UPnP device description root"));
    }
    let base = root
        .children()
        .find(|child| is_named(*child, "URLBase"))
        .and_then(|node| {
            let text = text_of(node);
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_owned())
        })
        .map_or_else(
            || Ok(description_url.to_owned()),
            |url_base| resolve_url(description_url, &url_base),
        )?;

    let service = root
        .descendants()
        .find(|node| {
            is_named(*node, "service")
                && node
                    .children()
                    .find(|child| is_named(*child, "serviceType"))
                    .map(text_of)
                    .is_some_and(|text| text.trim().split(':').nth(3) == Some("ContentDirectory"))
        })
        .ok_or_else(|| invalid_description("device has no ContentDirectory service"))?;
    let service_type = child_text(service, "serviceType")
        .map(|text| text.trim().to_owned())
        .ok_or_else(|| invalid_description("device has no ContentDirectory service"))?;
    validate_service_type(&service_type)?;
    let control_raw = child_text(service, "controlURL").unwrap_or_default();
    let control_raw = control_raw.trim();
    let event_raw = child_text(service, "eventSubURL").unwrap_or_default();
    let event_raw = event_raw.trim();
    if control_raw.is_empty() {
        return Err(invalid_description(
            "ContentDirectory service has no controlURL",
        ));
    }
    Ok(ContentDirectoryService {
        service_type,
        control_url: resolve_url(&base, control_raw)?,
        event_sub_url: if event_raw.is_empty() {
            None
        } else {
            Some(resolve_url(&base, event_raw)?)
        },
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowseFlag {
    DirectChildren,
    Metadata,
}

impl BrowseFlag {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DirectChildren => "BrowseDirectChildren",
            Self::Metadata => "BrowseMetadata",
        }
    }
}

/// Parameters for one SOAP Browse call. Out-of-range indices and counts are
/// clamped when the request is built; object ids and sort criteria are escaped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowseSelection {
    pub object_id: String,
    pub flag: BrowseFlag,
    pub starting_index: u32,
    pub requested_count: usize,
    pub sort_criteria: String,
}

impl BrowseSelection {
    pub fn children(object_id: impl Into<String>) -> Self {
        Self {
            object_id: object_id.into(),
            flag: BrowseFlag::DirectChildren,
            starting_index: 0,
            requested_count: DEFAULT_PAGE_SIZE,
            sort_criteria: String::new(),
        }
    }

    pub fn metadata(object_id: impl Into<String>) -> Self {
        Self {
            object_id: object_id.into(),
            flag: BrowseFlag::Metadata,
            starting_index: 0,
            requested_count: 1,
            sort_criteria: String::new(),
        }
    }
}

/// A SOAP POST. `Debug` hides the endpoint and body so credentials or query
/// tokens in a device-supplied URL never reach a log.
#[derive(Clone, PartialEq, Eq)]
pub struct SoapRequest {
    pub url: String,
    pub soap_action: String,
    pub body: String,
}

impl fmt::Debug for SoapRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SoapRequest")
            .field("url", &redacted_url(&self.url))
            .field("soap_action", &self.soap_action)
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

/// A single unredirected SOAP response. Header values are redacted in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct SoapResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl fmt::Debug for SoapResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SoapResponse")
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
pub trait ContentDirectoryTransport {
    fn post(&self, request: &SoapRequest, deadline: Instant) -> Result<SoapResponse, BrowseError>;
}

fn escape_xml(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn validate_field(
    value: &str,
    max: usize,
    kind: BrowseErrorKind,
    message: &'static str,
) -> Result<(), BrowseError> {
    if value.is_empty() || value.len() > max || value.chars().any(|ch| ch.is_control()) {
        return Err(BrowseError::new(kind, message));
    }
    Ok(())
}

/// Build one bounded, escaped SOAP Browse request.
pub fn build_browse_request(
    service: &ContentDirectoryService,
    selection: BrowseSelection,
) -> Result<SoapRequest, BrowseError> {
    validate_service_type(&service.service_type)?;
    net_upnp::validate_location(&service.control_url)?;
    validate_field(
        &selection.object_id,
        MAX_ID_LEN,
        BrowseErrorKind::InvalidRequest,
        "invalid UPnP object id",
    )?;
    if !selection.sort_criteria.is_empty() {
        validate_field(
            &selection.sort_criteria,
            MAX_SORT_LEN,
            BrowseErrorKind::InvalidRequest,
            "invalid UPnP sort criteria",
        )?;
    }
    let action = format!("\"{}#Browse\"", service.service_type);
    let body = format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>",
            "<s:Envelope xmlns:s=\"{soap_ns}\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">",
            "<s:Body><u:Browse xmlns:u=\"{service}\">",
            "<ObjectID>{object_id}</ObjectID>",
            "<BrowseFlag>{flag}</BrowseFlag>",
            "<StartingIndex>{index}</StartingIndex>",
            "<RequestedCount>{count}</RequestedCount>",
            "<SortCriteria>{sort}</SortCriteria>",
            "</u:Browse></s:Body></s:Envelope>"
        ),
        soap_ns = SOAP_NS,
        service = escape_xml(&service.service_type),
        object_id = escape_xml(&selection.object_id),
        flag = selection.flag.as_str(),
        index = selection.starting_index.min(MAX_OFFSET),
        count = selection.requested_count.clamp(1, MAX_PAGE_SIZE),
        sort = escape_xml(&selection.sort_criteria),
    );
    Ok(SoapRequest {
        url: service.control_url.clone(),
        soap_action: action,
        body,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Container,
    Item,
}

/// One playable representation. `Debug` redacts the URL.
#[derive(Clone, PartialEq, Eq)]
pub struct MediaResource {
    pub url: String,
    pub protocol_info: String,
    pub duration_secs: Option<u32>,
    pub size: Option<u64>,
}

impl fmt::Debug for MediaResource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaResource")
            .field("url", &redacted_url(&self.url))
            .field("protocol_info", &self.protocol_info)
            .field("duration_secs", &self.duration_secs)
            .field("size", &self.size)
            .finish()
    }
}

/// One DIDL-Lite item or container. `display_name` is sanitized for UI use;
/// URLs are kept for playback but redacted in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct MediaEntry {
    pub id: String,
    pub parent_id: String,
    pub display_name: String,
    pub class: String,
    pub kind: EntryKind,
    pub resources: Vec<MediaResource>,
    pub artwork_url: Option<String>,
}

impl MediaEntry {
    /// First playable URL, if the server supplied one.
    pub fn playable_url(&self) -> Option<&str> {
        self.resources.first().map(|resource| resource.url.as_str())
    }

    pub fn duration_secs(&self) -> Option<u32> {
        self.resources
            .first()
            .and_then(|resource| resource.duration_secs)
    }

    pub fn size(&self) -> Option<u64> {
        self.resources.first().and_then(|resource| resource.size)
    }
}

impl fmt::Debug for MediaEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaEntry")
            .field("id", &self.id)
            .field("parent_id", &self.parent_id)
            .field("display_name", &self.display_name)
            .field("class", &self.class)
            .field("kind", &self.kind)
            .field("resources", &self.resources)
            .field(
                "artwork_url",
                &self.artwork_url.as_deref().map(redacted_url),
            )
            .finish()
    }
}

/// One sorted page plus the server's pagination metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowsePage {
    pub entries: Vec<MediaEntry>,
    pub total_matches: u32,
    pub update_id: u32,
}

fn check_xml_bounds(root: Node<'_, '_>) -> Result<(), BrowseError> {
    let mut stack = vec![(root, 1usize)];
    let mut elements = 0;
    while let Some((node, depth)) = stack.pop() {
        if !node.is_element() {
            continue;
        }
        elements += 1;
        if depth > MAX_XML_DEPTH || elements > MAX_XML_ELEMENTS {
            return Err(malformed("UPnP XML nesting or element count is too large"));
        }
        for child in node.children().filter(|child| child.is_element()) {
            stack.push((child, depth + 1));
        }
    }
    Ok(())
}

fn sanitize_display(text: &str, fallback: &str) -> String {
    let collapsed = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let source = if collapsed.is_empty() {
        fallback
    } else {
        &collapsed
    };
    source.chars().take(MAX_DISPLAY_LEN).collect()
}

fn validate_object_id(id: &str, allow_empty: bool) -> Result<(), BrowseError> {
    if id.len() > MAX_ID_LEN
        || id.chars().any(|ch| ch.is_control())
        || (id.is_empty() && !allow_empty)
    {
        return Err(malformed("UPnP object id is missing or malformed"));
    }
    Ok(())
}

fn parse_duration(text: &str) -> Result<u32, BrowseError> {
    let invalid = || malformed("UPnP media duration is malformed");
    let clock = match text.split_once('.') {
        Some((clock, fraction)) => {
            if fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(invalid());
            }
            clock
        }
        None => text,
    };
    let mut parts = clock.split(':');
    let (hours, minutes, seconds) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(hours), Some(minutes), Some(seconds), None) => (hours, minutes, seconds),
        _ => return Err(invalid()),
    };
    if [hours, minutes, seconds].iter().any(|part| {
        part.is_empty() || part.len() > 3 || !part.bytes().all(|byte| byte.is_ascii_digit())
    }) {
        return Err(invalid());
    }
    let hours = hours.parse::<u32>().map_err(|_| invalid())?;
    let minutes = minutes.parse::<u32>().map_err(|_| invalid())?;
    let seconds = seconds.parse::<u32>().map_err(|_| invalid())?;
    if minutes > 59 || seconds > 59 {
        return Err(invalid());
    }
    hours
        .checked_mul(3600)
        .and_then(|value| value.checked_add(minutes * 60))
        .and_then(|value| value.checked_add(seconds))
        .ok_or_else(invalid)
}

fn parse_number_u32(text: &str, message: &'static str) -> Result<u32, BrowseError> {
    text.trim().parse::<u32>().map_err(|_| malformed(message))
}

fn parse_entry(
    node: Node<'_, '_>,
    node_kind: EntryKind,
    service: &ContentDirectoryService,
) -> Result<MediaEntry, BrowseError> {
    let id = node.attribute("id").unwrap_or_default();
    validate_object_id(id, false)?;
    let parent_id = node.attribute("parentID").unwrap_or_default();
    validate_object_id(parent_id, true)?;
    let title = node
        .children()
        .find(|child| is_named_or_unqualified(*child, "title", DC_NS))
        .map(text_of)
        .unwrap_or_default();
    let class_raw = node
        .children()
        .find(|child| is_named_or_unqualified(*child, "class", UPNP_NS))
        .map(text_of)
        .unwrap_or_default();
    let fallback_class = match node_kind {
        EntryKind::Container => "object.container",
        EntryKind::Item => "object.item",
    };
    let class = sanitize_display(&class_raw, fallback_class);
    let display_name = sanitize_display(&title, id);

    let mut resources = Vec::new();
    let mut artwork_url = None;
    for child in node.children().filter(|child| child.is_element()) {
        if is_named(child, "res") {
            if resources.len() >= MAX_RESOURCES {
                return Err(malformed("UPnP item has too many resources"));
            }
            // DIDL-Lite normally puts the URI in the text node; some servers
            // use a `url` attribute instead.
            let resource_url = child
                .attribute("url")
                .map(str::to_owned)
                .unwrap_or_else(|| text_of(child));
            let url = resolve_url(&service.control_url, resource_url.trim())?;
            let protocol_info = child.attribute("protocolInfo").unwrap_or_default();
            validate_field(
                protocol_info,
                MAX_TEXT_LEN,
                BrowseErrorKind::MalformedResponse,
                "UPnP resource protocolInfo is malformed",
            )?;
            let duration_secs = match child.attribute("duration") {
                Some(duration) => Some(parse_duration(duration)?),
                None => None,
            };
            let size = match child.attribute("size") {
                Some(size) => Some(
                    size.parse::<u64>()
                        .map_err(|_| malformed("UPnP resource size is malformed"))?,
                ),
                None => None,
            };
            resources.push(MediaResource {
                url,
                protocol_info: protocol_info.to_owned(),
                duration_secs,
                size,
            });
        } else if artwork_url.is_none()
            && (is_named_or_unqualified(child, "albumArtURI", UPNP_NS)
                || is_named_or_unqualified(child, "icon", DIDL_NS))
        {
            let uri = text_of(child);
            if !uri.is_empty() {
                artwork_url = Some(resolve_url(&service.control_url, &uri)?);
            }
        }
    }
    Ok(MediaEntry {
        id: id.to_owned(),
        parent_id: parent_id.to_owned(),
        display_name,
        class,
        kind: node_kind,
        resources,
        artwork_url,
    })
}

fn sort_entries(entries: &mut [MediaEntry]) {
    entries.sort_by(|left, right| {
        let left_kind = if left.kind == EntryKind::Container {
            0
        } else {
            1
        };
        let right_kind = if right.kind == EntryKind::Container {
            0
        } else {
            1
        };
        left_kind
            .cmp(&right_kind)
            .then_with(|| {
                left.display_name
                    .to_lowercase()
                    .cmp(&right.display_name.to_lowercase())
            })
            .then_with(|| left.id.cmp(&right.id))
    });
}

fn parse_didl(
    xml: &str,
    service: &ContentDirectoryService,
) -> Result<Vec<MediaEntry>, BrowseError> {
    if xml.len() > MAX_DIDL_BODY {
        return Err(BrowseError::new(
            BrowseErrorKind::TooLarge,
            "UPnP DIDL-Lite result is too large",
        ));
    }
    let document = parse_xml(xml, "UPnP DIDL-Lite result is malformed")?;
    let root = document.root_element();
    if !is_named(root, "DIDL-Lite")
        || root
            .tag_name()
            .namespace()
            .is_some_and(|namespace| namespace != DIDL_NS)
    {
        return Err(malformed("UPnP response has no DIDL-Lite result"));
    }
    check_xml_bounds(root)?;
    let mut entries = Vec::new();
    for child in root.children().filter(|child| child.is_element()) {
        let kind = if is_named(child, "container") {
            EntryKind::Container
        } else if is_named(child, "item") {
            EntryKind::Item
        } else {
            continue;
        };
        if entries.len() >= MAX_PAGE_SIZE {
            return Err(malformed("UPnP result has too many entries"));
        }
        entries.push(parse_entry(child, kind, service)?);
    }
    Ok(entries)
}

/// Parse one SOAP Browse response into a sorted page. XML is size- and
/// node-bounded and DTD/external entities are disabled by [`parse_xml`].
pub fn parse_browse_response(
    xml: &str,
    service: &ContentDirectoryService,
) -> Result<BrowsePage, BrowseError> {
    if xml.is_empty() || xml.len() > MAX_SOAP_BODY {
        return Err(BrowseError::new(
            BrowseErrorKind::TooLarge,
            "UPnP SOAP response is empty or too large",
        ));
    }
    let document = parse_xml(xml, "UPnP SOAP response is malformed or too complex")?;
    let envelope = document.root_element();
    if !is_named_in(envelope, "Envelope", SOAP_NS)
        || envelope.descendants().any(|node| is_named(node, "Fault"))
    {
        return Err(BrowseError::new(
            BrowseErrorKind::Protocol,
            "UPnP SOAP call failed",
        ));
    }
    let body = envelope
        .children()
        .find(|child| is_named_in(*child, "Body", SOAP_NS))
        .and_then(|body| {
            body.children()
                .find(|child| is_named(*child, "BrowseResponse"))
        })
        .ok_or_else(|| malformed("UPnP SOAP response has no BrowseResponse"))?;
    let result = child_text(body, "Result").unwrap_or_default();
    let number_returned = parse_number_u32(
        &child_text(body, "NumberReturned").unwrap_or_default(),
        "UPnP NumberReturned is malformed",
    )?;
    let total_matches = parse_number_u32(
        &child_text(body, "TotalMatches").unwrap_or_default(),
        "UPnP TotalMatches is malformed",
    )?;
    let update_id = parse_number_u32(
        &child_text(body, "UpdateID").unwrap_or_default(),
        "UPnP UpdateID is malformed",
    )?;
    let mut entries = if result.is_empty() {
        Vec::new()
    } else {
        parse_didl(&result, service)?
    };
    if number_returned as usize != entries.len() {
        return Err(malformed("UPnP NumberReturned does not match the result"));
    }
    sort_entries(&mut entries);
    Ok(BrowsePage {
        entries,
        total_matches,
        update_id,
    })
}

fn check_soap_response(response: SoapResponse, deadline: Instant) -> Result<String, BrowseError> {
    let timed_out = || BrowseError::new(BrowseErrorKind::Timeout, "UPnP browse timed out");
    if Instant::now() >= deadline {
        return Err(timed_out());
    }
    if (300..400).contains(&response.status) {
        return Err(BrowseError::new(
            BrowseErrorKind::Protocol,
            "UPnP browse refused a redirect",
        ));
    }
    if !(200..300).contains(&response.status) {
        return Err(BrowseError::new(
            BrowseErrorKind::Protocol,
            "UPnP browse response was not successful",
        ));
    }
    if response.headers.len() > MAX_HEADERS {
        return Err(BrowseError::new(
            BrowseErrorKind::Protocol,
            "UPnP browse response headers are too large",
        ));
    }
    let mut total = 0;
    let mut xml_type = false;
    for (name, value) in &response.headers {
        total += name.len() + value.len();
        if total > MAX_HEADER_BYTES || name.len() > MAX_HEADER_LEN || value.len() > MAX_HEADER_LEN {
            return Err(BrowseError::new(
                BrowseErrorKind::Protocol,
                "UPnP browse response headers are too large",
            ));
        }
        match name.to_ascii_lowercase().as_str() {
            "content-type" => {
                let media = value.split(';').next().unwrap_or_default().trim();
                xml_type = media.eq_ignore_ascii_case("text/xml")
                    || media.eq_ignore_ascii_case("application/xml")
                    || media.to_ascii_lowercase().ends_with("+xml");
            }
            "content-encoding" if !value.trim().eq_ignore_ascii_case("identity") => {
                return Err(BrowseError::new(
                    BrowseErrorKind::Protocol,
                    "UPnP browse response must use identity encoding",
                ));
            }
            "content-length"
                if value
                    .trim()
                    .parse::<usize>()
                    .is_ok_and(|len| len > MAX_SOAP_BODY) =>
            {
                return Err(BrowseError::new(
                    BrowseErrorKind::TooLarge,
                    "UPnP SOAP response is too large",
                ));
            }
            _ => {}
        }
    }
    if !xml_type {
        return Err(BrowseError::new(
            BrowseErrorKind::Protocol,
            "UPnP browse response is not XML",
        ));
    }
    if response.body.len() > MAX_SOAP_BODY {
        return Err(BrowseError::new(
            BrowseErrorKind::TooLarge,
            "UPnP SOAP response is too large",
        ));
    }
    std::str::from_utf8(&response.body)
        .map(str::to_owned)
        .map_err(|_| malformed("UPnP SOAP response is not UTF-8"))
}

/// Bounds for one browser instance. Exceeding a bound is an error, never a
/// silent truncation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowseLimits {
    pub max_entries: usize,
    pub max_depth: usize,
    pub page_size: usize,
}

impl Default for BrowseLimits {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
            max_depth: DEFAULT_MAX_DEPTH,
            page_size: DEFAULT_PAGE_SIZE,
        }
    }
}

/// A bounded ContentDirectory browser with a visited-container cycle guard.
pub struct UpnpBrowser<T: ContentDirectoryTransport> {
    service: ContentDirectoryService,
    transport: T,
    limits: BrowseLimits,
    visited: HashSet<String>,
    path: Vec<String>,
}

impl<T: ContentDirectoryTransport> UpnpBrowser<T> {
    pub fn new(service: ContentDirectoryService, transport: T) -> Self {
        Self::with_limits(service, transport, BrowseLimits::default())
    }

    pub fn with_limits(
        service: ContentDirectoryService,
        transport: T,
        limits: BrowseLimits,
    ) -> Self {
        Self {
            service,
            transport,
            limits,
            visited: HashSet::new(),
            path: Vec::new(),
        }
    }

    pub fn service(&self) -> &ContentDirectoryService {
        &self.service
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    pub fn path(&self) -> &[String] {
        &self.path
    }

    /// Forget the visited set and navigation stack before starting at the root.
    pub fn reset(&mut self) {
        self.visited.clear();
        self.path.clear();
    }

    /// Start at the ContentDirectory root.
    pub fn browse_root(&mut self) -> Result<BrowsePage, BrowseError> {
        self.reset();
        self.enter(ROOT_ID)?;
        self.browse_all(ROOT_ID)
    }

    /// Enter a nested container and read all of its children.
    pub fn browse_children(&mut self, object_id: &str) -> Result<BrowsePage, BrowseError> {
        self.enter(object_id)?;
        self.browse_all(object_id)
    }

    /// Leave the current container; the visited set is retained so a loop back
    /// into it is still rejected.
    pub fn go_up(&mut self) -> Option<String> {
        self.path.pop()
    }

    /// Fetch a single page without changing navigation state.
    pub fn browse_page(
        &self,
        object_id: &str,
        starting_index: u32,
        requested_count: usize,
    ) -> Result<BrowsePage, BrowseError> {
        self.browse_page_at(
            object_id,
            starting_index,
            requested_count,
            Instant::now() + TOTAL_TIMEOUT,
        )
    }

    pub fn browse_page_at(
        &self,
        object_id: &str,
        starting_index: u32,
        requested_count: usize,
        deadline: Instant,
    ) -> Result<BrowsePage, BrowseError> {
        validate_object_id(object_id, false)?;
        let selection = BrowseSelection {
            object_id: object_id.to_owned(),
            flag: BrowseFlag::DirectChildren,
            starting_index,
            requested_count,
            sort_criteria: String::new(),
        };
        self.send(selection, deadline)
    }

    /// Fetch the metadata of one object (a media item or a container).
    pub fn browse_metadata(&self, object_id: &str) -> Result<MediaEntry, BrowseError> {
        self.send(
            BrowseSelection::metadata(object_id),
            Instant::now() + TOTAL_TIMEOUT,
        )?
        .entries
        .into_iter()
        .next()
        .ok_or_else(|| {
            BrowseError::new(
                BrowseErrorKind::Protocol,
                "UPnP BrowseMetadata returned no entry",
            )
        })
    }

    fn enter(&mut self, object_id: &str) -> Result<(), BrowseError> {
        validate_object_id(object_id, false)?;
        if self.path.len() >= self.limits.max_depth {
            return Err(BrowseError::new(
                BrowseErrorKind::Depth,
                "maximum UPnP browse depth exceeded",
            ));
        }
        if self.visited.contains(object_id) {
            return Err(BrowseError::new(
                BrowseErrorKind::Cycle,
                "UPnP container cycle detected",
            ));
        }
        self.visited.insert(object_id.to_owned());
        self.path.push(object_id.to_owned());
        Ok(())
    }

    fn send(
        &self,
        selection: BrowseSelection,
        deadline: Instant,
    ) -> Result<BrowsePage, BrowseError> {
        if Instant::now() >= deadline {
            return Err(BrowseError::new(
                BrowseErrorKind::Timeout,
                "UPnP browse timed out",
            ));
        }
        let request = build_browse_request(&self.service, selection)?;
        let response = self.transport.post(&request, deadline)?;
        parse_browse_response(&check_soap_response(response, deadline)?, &self.service)
    }

    fn browse_all(&self, object_id: &str) -> Result<BrowsePage, BrowseError> {
        let page_size = self.limits.page_size.clamp(1, MAX_PAGE_SIZE);
        let mut entries = Vec::new();
        let mut index = 0u32;
        let mut expected_total = None;
        let mut expected_update = None;
        while entries.len() < self.limits.max_entries {
            let page = self.browse_page(object_id, index, page_size)?;
            if expected_total.is_some_and(|total| total != page.total_matches)
                || expected_update.is_some_and(|update| update != page.update_id)
            {
                return Err(malformed("UPnP pagination metadata changed mid-browse"));
            }
            expected_total = Some(page.total_matches);
            expected_update = Some(page.update_id);
            if page.entries.is_empty() {
                break;
            }
            let returned = page.entries.len();
            if entries.len() + returned > self.limits.max_entries {
                return Err(BrowseError::new(
                    BrowseErrorKind::TooLarge,
                    "UPnP container has too many entries",
                ));
            }
            index = index.saturating_add(returned as u32);
            entries.extend(page.entries);
            if index >= page.total_matches || index >= MAX_OFFSET {
                if index >= MAX_OFFSET && index < page.total_matches {
                    return Err(BrowseError::new(
                        BrowseErrorKind::TooLarge,
                        "UPnP container has too many entries",
                    ));
                }
                break;
            }
        }
        sort_entries(&mut entries);
        Ok(BrowsePage {
            entries,
            total_matches: expected_total.unwrap_or(0),
            update_id: expected_update.unwrap_or(0),
        })
    }
}

/// The real SOAP transport. No redirects, proxies or compressed bodies.
#[derive(Debug, Default)]
pub struct UreqSoapTransport;

impl ContentDirectoryTransport for UreqSoapTransport {
    fn post(&self, request: &SoapRequest, deadline: Instant) -> Result<SoapResponse, BrowseError> {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or_else(|| BrowseError::new(BrowseErrorKind::Timeout, "UPnP browse timed out"))?;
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
        let mut response = agent
            .post(request.url.as_str())
            .header("SOAPAction", request.soap_action.as_str())
            .header("Content-Type", "text/xml; charset=utf-8")
            .send(request.body.as_str())
            .map_err(map_ureq_error)?;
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
        while body.len() <= MAX_SOAP_BODY {
            if Instant::now() >= deadline {
                return Err(BrowseError::new(
                    BrowseErrorKind::Timeout,
                    "UPnP browse timed out",
                ));
            }
            let room = (MAX_SOAP_BODY + 1 - body.len()).min(buffer.len());
            match reader.read(&mut buffer[..room]) {
                Ok(0) => break,
                Ok(count) => body.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    return Err(BrowseError::new(
                        BrowseErrorKind::Transport,
                        "could not read the UPnP SOAP response",
                    ))
                }
            }
        }
        Ok(SoapResponse {
            status,
            headers,
            body,
        })
    }
}

fn map_ureq_error(error: ureq::Error) -> BrowseError {
    match error {
        ureq::Error::Timeout(_) => {
            BrowseError::new(BrowseErrorKind::Timeout, "UPnP browse timed out")
        }
        ureq::Error::TooManyRedirects | ureq::Error::LargeResponseHeader(..) => BrowseError::new(
            BrowseErrorKind::Protocol,
            "UPnP browse refused a redirect or oversized headers",
        ),
        ureq::Error::BadUri(_) => BrowseError::new(
            BrowseErrorKind::InvalidUrl,
            "UPnP URL is unsafe or leaves the device",
        ),
        _ => BrowseError::new(
            BrowseErrorKind::Transport,
            "could not browse the UPnP ContentDirectory",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    const LOCATION: &str = "http://192.0.2.10:80/desc.xml";
    const DESCRIPTION: &str = concat!(
        r#"<?xml version="1.0"?><root xmlns="urn:schemas-upnp-org:device-1-0">"#,
        r#"<URLBase>http://192.0.2.10:80/</URLBase><device><serviceList><service>"#,
        r#"<serviceType>urn:schemas-upnp-org:service:ContentDirectory:1</serviceType>"#,
        r#"<controlURL>/upnp/control/cd</controlURL>"#,
        r#"<eventSubURL>./upnp/event/cd</eventSubURL>"#,
        r#"</service></serviceList></device></root>"#
    );

    fn service() -> ContentDirectoryService {
        parse_content_directory(DESCRIPTION, LOCATION).expect("ContentDirectory service")
    }

    fn didl(inner: &str) -> String {
        format!(
            r#"<DIDL-Lite xmlns="{DIDL_NS}" xmlns:dc="{DC_NS}" xmlns:upnp="{UPNP_NS}">{inner}</DIDL-Lite>"#
        )
    }

    fn soap(didl_xml: &str, number: usize, total: usize, update: u32) -> String {
        format!(
            concat!(
                r#"<?xml version="1.0"?><s:Envelope xmlns:s="{soap_ns}"><s:Body>"#,
                r#"<u:BrowseResponse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1">"#,
                r#"<Result>{result}</Result><NumberReturned>{number}</NumberReturned>"#,
                r#"<TotalMatches>{total}</TotalMatches><UpdateID>{update}</UpdateID>"#,
                r#"</u:BrowseResponse></s:Body></s:Envelope>"#
            ),
            soap_ns = SOAP_NS,
            result = escape_xml(didl_xml),
            number = number,
            total = total,
            update = update,
        )
    }

    #[derive(Default)]
    struct FakeTransport {
        responses: RefCell<VecDeque<String>>,
        requests: RefCell<Vec<SoapRequest>>,
        status: u16,
    }

    impl FakeTransport {
        fn new(responses: &[&str]) -> Self {
            Self {
                responses: RefCell::new(
                    responses
                        .iter()
                        .map(|response| (*response).to_owned())
                        .collect(),
                ),
                requests: RefCell::new(Vec::new()),
                status: 200,
            }
        }
    }

    impl ContentDirectoryTransport for FakeTransport {
        fn post(
            &self,
            request: &SoapRequest,
            _deadline: Instant,
        ) -> Result<SoapResponse, BrowseError> {
            self.requests.borrow_mut().push(request.clone());
            let body = self
                .responses
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| soap("", 0, 0, 0));
            Ok(SoapResponse {
                status: self.status,
                headers: vec![("content-type".into(), "text/xml; charset=utf-8".into())],
                body: body.into_bytes(),
            })
        }
    }

    #[test]
    fn service_parsing_resolves_relative_and_absolute_urls() {
        let parsed = service();
        assert_eq!(
            parsed.service_type,
            "urn:schemas-upnp-org:service:ContentDirectory:1"
        );
        assert_eq!(parsed.control_url, "http://192.0.2.10:80/upnp/control/cd");
        assert_eq!(
            parsed.event_sub_url.as_deref(),
            Some("http://192.0.2.10:80/upnp/event/cd")
        );
        let absolute = DESCRIPTION.replace(
            "/upnp/control/cd",
            "http://192.0.2.10:80/other/control?token=abc",
        );
        assert_eq!(
            parse_content_directory(&absolute, LOCATION)
                .unwrap()
                .control_url,
            "http://192.0.2.10:80/other/control?token=abc"
        );
        let pretty = DESCRIPTION
            .replace("<serviceType>", "<serviceType>\n  ")
            .replace("</serviceType>", "\n  </serviceType>")
            .replace("<controlURL>", "<controlURL>\n  ")
            .replace("</controlURL>", "\n  </controlURL>");
        assert_eq!(
            parse_content_directory(&pretty, LOCATION)
                .unwrap()
                .control_url,
            "http://192.0.2.10:80/upnp/control/cd"
        );
        let no_event = DESCRIPTION.replace("./upnp/event/cd", "");
        assert_eq!(
            parse_content_directory(&no_event, LOCATION)
                .unwrap()
                .event_sub_url,
            None
        );
    }

    #[test]
    fn cross_host_urls_and_bad_descriptions_are_rejected() {
        for control in [
            "http://192.0.2.99/upnp/control/cd",
            "http://user:pass@192.0.2.10/upnp/control/cd",
            "//192.0.2.99/upnp/control/cd",
            "../../../upnp/control/cd",
        ] {
            let xml = DESCRIPTION.replace("/upnp/control/cd", control);
            assert_eq!(
                parse_content_directory(&xml, LOCATION).unwrap_err().kind,
                BrowseErrorKind::InvalidUrl,
                "{control}"
            );
        }
        let cross_origin_base =
            DESCRIPTION.replace("http://192.0.2.10:80/", "http://192.0.2.99:80/");
        assert_eq!(
            parse_content_directory(&cross_origin_base, LOCATION)
                .unwrap_err()
                .kind,
            BrowseErrorKind::InvalidUrl
        );
        let xxe = format!(
            "<!DOCTYPE root [<!ENTITY x SYSTEM \"file:///etc/passwd\">]>{}",
            DESCRIPTION
        );
        assert_eq!(
            parse_content_directory(&xxe, LOCATION).unwrap_err().kind,
            BrowseErrorKind::MalformedResponse
        );
        assert_eq!(
            parse_content_directory("<root/>", LOCATION)
                .unwrap_err()
                .kind,
            BrowseErrorKind::InvalidDescription
        );
        assert_eq!(
            parse_content_directory(DESCRIPTION, "http://user@192.0.2.10/desc.xml")
                .unwrap_err()
                .kind,
            BrowseErrorKind::InvalidUrl
        );
    }

    #[test]
    fn soap_request_escapes_fields_and_bounds_counts() {
        let selection = BrowseSelection {
            object_id: "0/&\"<'x".into(),
            flag: BrowseFlag::Metadata,
            starting_index: u32::MAX,
            requested_count: usize::MAX,
            sort_criteria: "+dc:title&\"<".into(),
        };
        let request = build_browse_request(&service(), selection).expect("SOAP request");
        assert_eq!(request.url, "http://192.0.2.10:80/upnp/control/cd");
        assert_eq!(
            request.soap_action,
            "\"urn:schemas-upnp-org:service:ContentDirectory:1#Browse\""
        );
        assert!(request
            .body
            .contains("<ObjectID>0/&amp;&quot;&lt;&apos;x</ObjectID>"));
        assert!(request
            .body
            .contains("<SortCriteria>+dc:title&amp;&quot;&lt;</SortCriteria>"));
        assert!(request
            .body
            .contains(&format!("<StartingIndex>{MAX_OFFSET}</StartingIndex>")));
        assert!(request
            .body
            .contains(&format!("<RequestedCount>{MAX_PAGE_SIZE}</RequestedCount>")));
        assert!(request
            .body
            .contains("<BrowseFlag>BrowseMetadata</BrowseFlag>"));
        assert_eq!(
            build_browse_request(
                &service(),
                BrowseSelection {
                    object_id: String::new(),
                    ..BrowseSelection::children(ROOT_ID)
                }
            )
            .unwrap_err()
            .kind,
            BrowseErrorKind::InvalidRequest
        );
    }

    #[test]
    fn response_parser_reads_entries_resources_and_artwork() {
        let inner = concat!(
            r#"<container id="folder" parentID="0"><dc:title>Folder</dc:title>"#,
            r#"<upnp:class>object.container.storageFolder</upnp:class></container>"#,
            r#"<item id="movie" parentID="folder"><dc:title>  Movie &amp; More  </dc:title>"#,
            r#"<upnp:class>object.item.videoItem.movie</upnp:class>"#,
            r#"<upnp:albumArtURI>/art/cover.jpg?token=abc</upnp:albumArtURI>"#,
            r#"<res protocolInfo="http-get:*:video/mp4:*" duration="0:01:23.500" size="12345">"#,
            r#"http://192.0.2.10:80/media/movie.mp4</res></item>"#
        );
        let page = parse_browse_response(&soap(&didl(inner), 2, 2, 7), &service()).unwrap();
        assert_eq!(page.total_matches, 2);
        assert_eq!(page.update_id, 7);
        assert_eq!(page.entries.len(), 2);
        assert_eq!(page.entries[0].kind, EntryKind::Container);
        assert_eq!(page.entries[1].display_name, "Movie & More");
        assert_eq!(page.entries[1].id, "movie");
        assert_eq!(page.entries[1].parent_id, "folder");
        assert_eq!(page.entries[1].class, "object.item.videoItem.movie");
        let resource = &page.entries[1].resources[0];
        assert_eq!(resource.url, "http://192.0.2.10:80/media/movie.mp4");
        assert_eq!(resource.protocol_info, "http-get:*:video/mp4:*");
        assert_eq!(resource.duration_secs, Some(83));
        assert_eq!(resource.size, Some(12345));
        assert_eq!(
            page.entries[1].artwork_url.as_deref(),
            Some("http://192.0.2.10:80/art/cover.jpg?token=abc")
        );
    }

    #[test]
    fn malformed_xxe_oversize_and_cross_host_resources_are_rejected() {
        let s = service();
        let xxe = format!(
            r#"<?xml version="1.0"?><!DOCTYPE s [<!ENTITY x SYSTEM "file:///etc/passwd">]><s:Envelope xmlns:s="{SOAP_NS}"><s:Body><u:BrowseResponse><Result>&x;</Result><NumberReturned>0</NumberReturned><TotalMatches>0</TotalMatches><UpdateID>0</UpdateID></u:BrowseResponse></s:Body></s:Envelope>"#
        );
        assert_eq!(
            parse_browse_response(&xxe, &s).unwrap_err().kind,
            BrowseErrorKind::MalformedResponse
        );
        assert_eq!(
            parse_browse_response(&"x".repeat(MAX_SOAP_BODY + 1), &s)
                .unwrap_err()
                .kind,
            BrowseErrorKind::TooLarge
        );
        let fault =
            format!(r#"<s:Envelope xmlns:s="{SOAP_NS}"><s:Body><s:Fault/></s:Body></s:Envelope>"#);
        assert_eq!(
            parse_browse_response(&fault, &s).unwrap_err().kind,
            BrowseErrorKind::Protocol
        );
        let cross_host = didl(
            r#"<item id="x" parentID="0"><res protocolInfo="http-get:*:video/mp4:*" url="http://192.0.2.99/movie.mp4"/></item>"#,
        );
        assert_eq!(
            parse_browse_response(&soap(&cross_host, 1, 1, 1), &s)
                .unwrap_err()
                .kind,
            BrowseErrorKind::InvalidUrl
        );
        let nested = format!(
            "<item id=\"x\" parentID=\"0\">{}</item>",
            "<x>".repeat(MAX_XML_DEPTH + 2) + &"</x>".repeat(MAX_XML_DEPTH + 2)
        );
        assert_eq!(
            parse_browse_response(&soap(&didl(&nested), 1, 1, 1), &s)
                .unwrap_err()
                .kind,
            BrowseErrorKind::MalformedResponse
        );
    }

    #[test]
    fn browser_walks_root_nested_container_and_media_item() {
        let root = soap(
            &didl(concat!(
                r#"<container id="folder" parentID="0"><dc:title>Folder</dc:title>"#,
                r#"<upnp:class>object.container</upnp:class></container>"#
            )),
            1,
            1,
            3,
        );
        let nested = soap(
            &didl(concat!(
                r#"<item id="movie" parentID="folder"><dc:title>Movie</dc:title>"#,
                r#"<upnp:class>object.item.videoItem</upnp:class>"#,
                r#"<res protocolInfo="http-get:*:video/mp4:*" url="/media/movie.mp4"/></item>"#
            )),
            1,
            1,
            3,
        );
        let metadata = soap(
            &didl(concat!(
                r#"<item id="movie" parentID="folder"><dc:title>Movie</dc:title>"#,
                r#"<upnp:class>object.item.videoItem</upnp:class></item>"#
            )),
            1,
            1,
            3,
        );
        let transport = FakeTransport::new(&[&root, &nested, &metadata]);
        let mut browser = UpnpBrowser::new(service(), transport);
        let page = browser.browse_root().expect("root page");
        assert_eq!(page.entries[0].id, "folder");
        assert_eq!(browser.path(), &[ROOT_ID.to_owned()]);
        let nested_page = browser.browse_children("folder").expect("nested page");
        assert_eq!(
            nested_page.entries[0].playable_url(),
            Some("http://192.0.2.10:80/media/movie.mp4")
        );
        assert_eq!(browser.path().len(), 2);
        let item = browser.browse_metadata("movie").expect("metadata");
        assert_eq!(item.display_name, "Movie");
        let requests = browser.transport().requests.borrow();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].body.contains("<ObjectID>0</ObjectID>"));
        assert!(requests[1].body.contains("<ObjectID>folder</ObjectID>"));
        assert!(requests[2]
            .body
            .contains("<BrowseFlag>BrowseMetadata</BrowseFlag>"));
    }

    #[test]
    fn pagination_keeps_totals_update_ids_and_sorts_entries() {
        let first = soap(
            &didl(concat!(
                r#"<item id="b" parentID="0"><dc:title>zeta</dc:title><upnp:class>object.item</upnp:class></item>"#,
                r#"<container id="c" parentID="0"><dc:title>Alpha</dc:title><upnp:class>object.container</upnp:class></container>"#
            )),
            2,
            3,
            11,
        );
        let second = soap(
            &didl(
                r#"<item id="a" parentID="0"><dc:title>beta</dc:title><upnp:class>object.item</upnp:class></item>"#,
            ),
            1,
            3,
            11,
        );
        let transport = FakeTransport::new(&[&first, &second]);
        let mut browser = UpnpBrowser::with_limits(
            service(),
            transport,
            BrowseLimits {
                page_size: 2,
                ..BrowseLimits::default()
            },
        );
        let page = browser.browse_root().unwrap();
        assert_eq!(page.total_matches, 3);
        assert_eq!(page.update_id, 11);
        assert_eq!(
            page.entries
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ["c", "a", "b"]
        );
        let requests = browser.transport().requests.borrow();
        assert!(requests[0]
            .body
            .contains("<StartingIndex>0</StartingIndex>"));
        assert!(requests[1]
            .body
            .contains("<StartingIndex>2</StartingIndex>"));
    }

    #[test]
    fn cycle_and_depth_guards_stop_revisits() {
        let looped = soap(
            &didl(concat!(
                r#"<container id="0" parentID="0"><dc:title>Loop</dc:title>"#,
                r#"<upnp:class>object.container</upnp:class></container>"#
            )),
            1,
            1,
            1,
        );
        let transport = FakeTransport::new(&[&looped]);
        let mut browser = UpnpBrowser::new(service(), transport);
        browser.browse_root().unwrap();
        assert_eq!(
            browser.browse_children(ROOT_ID).unwrap_err().kind,
            BrowseErrorKind::Cycle
        );
        assert_eq!(browser.transport().requests.borrow().len(), 1);

        let child = soap(
            &didl(
                r#"<item id="x" parentID="0"><dc:title>X</dc:title><upnp:class>object.item</upnp:class></item>"#,
            ),
            1,
            1,
            1,
        );
        let transport = FakeTransport::new(&[&child]);
        let mut shallow = UpnpBrowser::with_limits(
            service(),
            transport,
            BrowseLimits {
                max_depth: 1,
                ..BrowseLimits::default()
            },
        );
        shallow.browse_root().unwrap();
        assert_eq!(
            shallow.browse_children("folder").unwrap_err().kind,
            BrowseErrorKind::Depth
        );
        assert_eq!(shallow.transport().requests.borrow().len(), 1);
        assert_eq!(shallow.go_up().as_deref(), Some(ROOT_ID));
    }

    #[test]
    fn ordering_is_deterministic_and_display_names_are_safe() {
        let inner = concat!(
            r#"<item id="2" parentID="0"><dc:title>  beta	item&#10;second  </dc:title><upnp:class>object.item</upnp:class></item>"#,
            r#"<item id="1" parentID="0"><dc:title>BETA ITEM SECOND</dc:title><upnp:class>object.item</upnp:class></item>"#,
            r#"<item id="3" parentID="0"></item>"#
        );
        let entries = parse_browse_response(&soap(&didl(inner), 3, 3, 1), &service())
            .unwrap()
            .entries;
        assert_eq!(entries[0].id, "3");
        assert_eq!(entries[0].display_name, "3");
        assert_eq!(entries[0].class, "object.item");
        assert_eq!(entries[1].id, "1");
        assert_eq!(entries[2].display_name, "beta item second");
        let long = format!(
            "<item id=\"long\" parentID=\"0\"><dc:title>{}</dc:title></item>",
            "x".repeat(MAX_DISPLAY_LEN + 20)
        );
        let entry = parse_browse_response(&soap(&didl(&long), 1, 1, 1), &service())
            .unwrap()
            .entries
            .remove(0);
        assert_eq!(entry.display_name.chars().count(), MAX_DISPLAY_LEN);
    }

    #[test]
    fn debug_and_errors_never_expose_urls_or_tokens() {
        let s = service();
        let parsed = parse_browse_response(
            &soap(
                &didl(concat!(
                    r#"<item id="x" parentID="0"><dc:title>X</dc:title>"#,
                    r#"<upnp:albumArtURI>/art/secret.jpg?token=art</upnp:albumArtURI>"#,
                    r#"<res protocolInfo="http-get:*:video/mp4:*" "#,
                    r#"url="http://192.0.2.10:80/media/secret.mp4?token=abc"/></item>"#
                )),
                1,
                1,
                1,
            ),
            &s,
        )
        .unwrap();
        let request = build_browse_request(&s, BrowseSelection::children(ROOT_ID)).unwrap();
        for shown in [
            format!("{:?}", request),
            format!("{:?}", s),
            format!("{:?}", parsed),
            format!("{:?}", parsed.entries[0]),
        ] {
            assert!(!shown.contains("token=abc"), "{shown}");
            assert!(!shown.contains("token=art"), "{shown}");
            assert!(!shown.contains("/media/secret.mp4"), "{shown}");
            assert!(!shown.contains("/art/secret.jpg"), "{shown}");
        }
        assert_eq!(
            parse_browse_response("not xml", &s).unwrap_err().message,
            "UPnP SOAP response is malformed or too complex"
        );
    }
}

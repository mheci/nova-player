//! SSDP/UPnP discovery foundation: M-SEARCH, response parsing, device-description
//! validation and a bounded UDP discovery controller. Discovery is synchronous;
//! UI callers should offload it to a worker.

use std::collections::HashSet;
use std::fmt;
use std::net::{Ipv6Addr, UdpSocket};
use std::time::{Duration, Instant};

const SSDP_MULTICAST: &str = "239.255.255.250:1900";
const MEDIA_SERVER_PREFIX: &str = "urn:schemas-upnp-org:device:MediaServer:";
const MAX_DATAGRAM: usize = 64 * 1024;
const MAX_DESCRIPTION: usize = 256 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_HEADER_LEN: usize = 4096;
const MAX_URL_LEN: usize = 8192;
const MAX_DEVICES: usize = 64;
const MAX_DISCOVERY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchTarget {
    MediaServer,
    RootDevice,
    All,
}

impl SearchTarget {
    fn urn(self) -> &'static str {
        match self {
            Self::MediaServer => "urn:schemas-upnp-org:device:MediaServer:1",
            Self::RootDevice => "upnp:rootdevice",
            Self::All => "ssdp:all",
        }
    }
}

/// MX is specified in seconds and must be between 1 and 5.
pub fn m_search_message(target: SearchTarget, mx_secs: u8) -> String {
    format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: {SSDP_MULTICAST}\r\nMAN: \"ssdp:discover\"\r\nMX: {}\r\nST: {}\r\n\r\n",
        mx_secs.clamp(1, 5),
        target.urn()
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpnpErrorKind {
    Socket,
    MalformedResponse,
    InvalidUrl,
    InvalidDescription,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpnpError {
    pub kind: UpnpErrorKind,
    pub message: String,
}

impl UpnpError {
    fn new(kind: UpnpErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl fmt::Display for UpnpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for UpnpError {}

fn io_error(action: &str, error: std::io::Error) -> UpnpError {
    UpnpError::new(UpnpErrorKind::Socket, format!("{action}: {error}"))
}

/// A parsed SSDP `200 OK` response. `location` is the device-description URL;
/// never log it or `usn` verbatim.
#[derive(Clone, PartialEq, Eq)]
pub struct DiscoveredDevice {
    pub location: String,
    pub usn: String,
    pub search_target: String,
}

impl fmt::Debug for DiscoveredDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscoveredDevice")
            .field("location", &redacted_url(&self.location))
            .field("usn", &self.usn)
            .field("search_target", &self.search_target)
            .finish()
    }
}

impl fmt::Display for DiscoveredDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "UPnP device {} ({}) at {}",
            self.usn,
            self.search_target,
            redacted_url(&self.location)
        )
    }
}

/// Strip userinfo, path, query and fragment from a discovered URL before logging.
fn redacted_url(url: &str) -> String {
    if validate_location(url).is_err() {
        return "<invalid device URL>".to_owned();
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return "<invalid device URL>".to_owned();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let suffix = &rest[authority_end..];
    let mut redacted = format!("{scheme}://{host}/…");
    if suffix.contains(['?', '#']) {
        redacted.push_str("?<redacted>");
    }
    redacted
}

fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_HEADER_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// Parse an SSDP datagram into LOCATION/USN/ST. Non-200 and malformed responses
/// are errors so the controller can ignore them without surfacing raw headers.
pub fn parse_ssdp_response(bytes: &[u8]) -> Result<DiscoveredDevice, UpnpError> {
    let malformed = || {
        UpnpError::new(
            UpnpErrorKind::MalformedResponse,
            "ignoring malformed SSDP response",
        )
    };
    if bytes.len() > MAX_DATAGRAM {
        return Err(malformed());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| malformed())?;
    let mut lines = text.split('\n');
    let status = lines.next().unwrap_or_default();
    let status = status.strip_suffix('\r').unwrap_or(status);
    let mut parts = status.split_whitespace();
    let version = parts.next().unwrap_or_default();
    let code = parts.next().unwrap_or_default();
    if !matches!(version, "HTTP/1.0" | "HTTP/1.1") || code != "200" {
        return Err(malformed());
    }

    let (mut location, mut usn, mut st) = (None, None, None);
    let mut count = 0;
    for line in lines {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            break;
        }
        if line.len() > MAX_HEADER_LEN {
            return Err(malformed());
        }
        let (name, value) = line.split_once(':').ok_or_else(malformed)?;
        if !valid_header_name(name) {
            return Err(malformed());
        }
        let value = value.trim();
        if value.len() > MAX_HEADER_LEN || value.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(malformed());
        }
        count += 1;
        if count > MAX_HEADERS {
            return Err(malformed());
        }
        match name.to_ascii_lowercase().as_str() {
            "location" => location = Some(value),
            "usn" => usn = Some(value),
            "st" => st = Some(value),
            _ => {}
        }
    }
    let location = location.filter(|v| !v.is_empty()).ok_or_else(malformed)?;
    let usn = usn.filter(|v| !v.is_empty()).ok_or_else(malformed)?;
    let st = st.filter(|v| !v.is_empty()).ok_or_else(malformed)?;
    validate_location(location)?;
    Ok(DiscoveredDevice {
        location: location.to_owned(),
        usn: usn.to_owned(),
        search_target: st.to_owned(),
    })
}

fn matches_target(st: &str, target: SearchTarget) -> bool {
    target == SearchTarget::All
        || st.eq_ignore_ascii_case(target.urn())
        || st.eq_ignore_ascii_case("ssdp:all")
        || (target == SearchTarget::MediaServer
            && st
                .get(..MEDIA_SERVER_PREFIX.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(MEDIA_SERVER_PREFIX)))
}

/// LOCATION must be a plain http(s) URL without credentials, whitespace or a
/// malformed port. The URL is never echoed back in the error.
pub fn validate_location(url: &str) -> Result<(), UpnpError> {
    let invalid = || {
        UpnpError::new(
            UpnpErrorKind::InvalidUrl,
            "ignoring SSDP response with an unsafe LOCATION URL",
        )
    };
    if url.is_empty()
        || url.len() > MAX_URL_LEN
        || url.contains('\\')
        || url.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(invalid());
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(invalid());
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(invalid());
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if valid_location_authority(authority).is_none()
        || !valid_percent_encoding(&rest[authority_end..])
    {
        return Err(invalid());
    }
    Ok(())
}

fn valid_location_authority(authority: &str) -> Option<()> {
    if authority.contains('@') {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        if rest[..end].parse::<Ipv6Addr>().is_err() {
            return None;
        }
        let tail = &rest[end + 1..];
        if !tail.is_empty() {
            location_port(tail.strip_prefix(':')?)?;
        }
        return Some(());
    }
    if authority.matches(':').count() > 1 || authority.contains(['[', ']']) {
        return None;
    }
    let host = match authority.split_once(':') {
        Some((host, port)) => {
            location_port(port)?;
            host
        }
        None => authority,
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.is_empty() || host.len() > 253 || !host.split('.').all(valid_host_label) {
        return None;
    }
    Some(())
}

fn valid_host_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn location_port(text: &str) -> Option<u16> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<u16>().ok().filter(|port| *port != 0)
}

fn valid_percent_encoding(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit()
            {
                return false;
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    true
}

/// Fields Nova needs from a UPnP device description (the document at LOCATION).
#[derive(Clone, PartialEq, Eq)]
pub struct DeviceDescription {
    pub friendly_name: String,
    pub device_type: String,
    pub udn: String,
    pub url_base: Option<String>,
}

impl fmt::Debug for DeviceDescription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceDescription")
            .field("friendly_name", &self.friendly_name)
            .field("device_type", &self.device_type)
            .field("udn", &self.udn)
            .field("url_base", &self.url_base.as_deref().map(redacted_url))
            .finish()
    }
}

impl fmt::Display for DeviceDescription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "UPnP device {} ({})", self.friendly_name, self.udn)?;
        match &self.url_base {
            Some(url) => write!(f, " at {}", redacted_url(url)),
            None => Ok(()),
        }
    }
}

fn is_named(node: roxmltree::Node<'_, '_>, name: &str) -> bool {
    node.is_element() && node.tag_name().name() == name
}

/// Validate the device-description XML without fetching it. Fetching LOCATION
/// belongs to the caller; this only checks the parts discovery depends on.
pub fn parse_device_description(xml: &str) -> Result<DeviceDescription, UpnpError> {
    let invalid =
        |message: &'static str| UpnpError::new(UpnpErrorKind::InvalidDescription, message);
    if xml.is_empty() || xml.len() > MAX_DESCRIPTION {
        return Err(invalid("device description is empty or too large"));
    }
    let doc = roxmltree::Document::parse(xml)
        .map_err(|_| invalid("device description is not valid XML"))?;
    let root = doc.root_element();
    if !is_named(root, "root") {
        return Err(invalid("device description has no UPnP root element"));
    }
    if root
        .tag_name()
        .namespace()
        .is_some_and(|ns| ns != "urn:schemas-upnp-org:device-1-0")
    {
        return Err(invalid("device description has the wrong UPnP namespace"));
    }
    let device = root
        .children()
        .find(|node| is_named(*node, "device"))
        .ok_or_else(|| invalid("device description has no device element"))?;
    let field = |name: &str| {
        device
            .children()
            .find(|node| is_named(*node, name))
            .and_then(|node| node.text())
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let url_base = root
        .children()
        .find(|node| is_named(*node, "URLBase"))
        .and_then(|node| node.text())
        .map(str::trim)
        .filter(|text| !text.is_empty());
    if let Some(base) = url_base {
        validate_location(base)?;
    }
    Ok(DeviceDescription {
        friendly_name: field("friendlyName")
            .ok_or_else(|| invalid("device description has no friendlyName"))?
            .to_owned(),
        device_type: field("deviceType")
            .ok_or_else(|| invalid("device description has no deviceType"))?
            .to_owned(),
        udn: field("UDN")
            .ok_or_else(|| invalid("device description has no UDN"))?
            .to_owned(),
        url_base: url_base.map(str::to_owned),
    })
}

fn push_device(
    devices: &mut Vec<DiscoveredDevice>,
    seen: &mut HashSet<String>,
    device: DiscoveredDevice,
    target: SearchTarget,
) -> bool {
    if devices.len() >= MAX_DEVICES
        || !matches_target(&device.search_target, target)
        || !seen.insert(device.usn.clone())
    {
        return false;
    }
    devices.push(device);
    true
}

/// Sends one M-SEARCH and collects unique matching responses until the timeout.
pub struct UpnpController {
    socket: UdpSocket,
    timeout: Duration,
}

impl UpnpController {
    pub fn new(timeout: Duration) -> Result<Self, UpnpError> {
        let socket = UdpSocket::bind("0.0.0.0:0")
            .map_err(|e| io_error("could not bind the SSDP socket", e))?;
        Ok(Self {
            socket,
            timeout: timeout.min(MAX_DISCOVERY),
        })
    }

    pub fn discover(&self, target: SearchTarget) -> Result<Vec<DiscoveredDevice>, UpnpError> {
        let deadline = Instant::now() + self.timeout;
        self.socket
            .set_read_timeout(Some(self.timeout))
            .map_err(|e| io_error("could not set the SSDP read timeout", e))?;
        let request = m_search_message(target, 1);
        self.socket
            .send_to(request.as_bytes(), SSDP_MULTICAST)
            .map_err(|e| io_error("could not send the SSDP M-SEARCH", e))?;

        let mut devices = Vec::new();
        let mut seen = HashSet::new();
        let mut buffer = [0u8; MAX_DATAGRAM];
        loop {
            if Instant::now() >= deadline {
                break;
            }
            match self.socket.recv_from(&mut buffer) {
                Ok((len, _)) => {
                    if let Ok(device) = parse_ssdp_response(&buffer[..len]) {
                        if push_device(&mut devices, &mut seen, device, target)
                            && devices.len() == MAX_DEVICES
                        {
                            break;
                        }
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    break
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(io_error("could not read the SSDP response", e)),
            }
        }
        Ok(devices)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nLOCATION: http://192.0.2.10:80/desc.xml\r\nUSN: uuid:abc::urn:schemas-upnp-org:device:MediaServer:1\r\nST: urn:schemas-upnp-org:device:MediaServer:1\r\n\r\n";
    const DESCRIPTION: &str = "<?xml version=\"1.0\"?>\n<root xmlns=\"urn:schemas-upnp-org:device-1-0\"><specVersion><major>1</major><minor>0</minor></specVersion><URLBase>http://192.0.2.10:80/</URLBase><device><deviceType>urn:schemas-upnp-org:device:MediaServer:1</deviceType><friendlyName>Living Room</friendlyName><UDN>uuid:abc</UDN></device></root>";

    #[test]
    fn m_search_has_required_headers_and_clamps_mx() {
        let message = m_search_message(SearchTarget::MediaServer, 99);
        assert!(message.starts_with("M-SEARCH * HTTP/1.1\r\n"));
        assert!(message.contains("HOST: 239.255.255.250:1900\r\n"));
        assert!(message.contains("MAN: \"ssdp:discover\"\r\n"));
        assert!(message.contains("MX: 5\r\n"));
        assert!(message.contains("ST: urn:schemas-upnp-org:device:MediaServer:1\r\n"));
        assert!(message.ends_with("\r\n\r\n"));
        assert!(m_search_message(SearchTarget::RootDevice, 0).contains("MX: 1\r\n"));
        assert!(m_search_message(SearchTarget::All, 2).contains("ST: ssdp:all\r\n"));
    }

    #[test]
    fn response_parser_reads_location_usn_and_st_case_insensitively() {
        let device = parse_ssdp_response(RESPONSE).expect("valid SSDP response");
        assert_eq!(device.location, "http://192.0.2.10:80/desc.xml");
        assert_eq!(
            device.usn,
            "uuid:abc::urn:schemas-upnp-org:device:MediaServer:1"
        );
        assert_eq!(
            device.search_target,
            "urn:schemas-upnp-org:device:MediaServer:1"
        );
    }

    #[test]
    fn response_parser_rejects_bad_status_headers_and_urls() {
        let error = parse_ssdp_response(b"HTTP/1.1 404 Not Found\r\n\r\n").unwrap_err();
        assert_eq!(error.kind, UpnpErrorKind::MalformedResponse);
        let error = parse_ssdp_response(b"HTTP/1.1 200 OK\r\nUSN: uuid:abc\r\n\r\n").unwrap_err();
        assert_eq!(error.kind, UpnpErrorKind::MalformedResponse);
        let error = parse_ssdp_response(b"HTTP/1.1 200 OK\r\nLOCATION: http://a.test/x\rX-Evil: no\r\nUSN: uuid:a\r\nST: X\r\n\r\n").unwrap_err();
        assert_eq!(error.kind, UpnpErrorKind::MalformedResponse);
        let error = parse_ssdp_response(
            b"HTTP/1.1 200 OK\r\nLOCATION: ftp://a.test/x\r\nUSN: uuid:a\r\nST: X\r\n\r\n",
        )
        .unwrap_err();
        assert_eq!(error.kind, UpnpErrorKind::InvalidUrl);
    }

    #[test]
    fn location_validation_rejects_credentials_and_malformed_ports() {
        for url in [
            "http://example.test:80/desc.xml",
            "https://[::1]:1900/desc.xml",
            "HTTP://example.test./desc.xml",
            "http://example.test?device=1",
            "http://example.test/a%20b.xml",
        ] {
            assert!(validate_location(url).is_ok(), "{url}");
        }
        for url in [
            "http://user:pass@example.test/desc.xml",
            "http://user@@example.test/desc.xml",
            "http://example.test:notaport/desc.xml",
            "http://example.test:80:90/desc.xml",
            "http://::1/desc.xml",
            "http://[::1]:80:90/desc.xml",
            "http://[not::ipv6]/desc.xml",
            "http://[]/desc.xml",
            "http://[::1]extra/desc.xml",
            "http://[::1]]:80/desc.xml",
            "http://example.test:0/desc.xml",
            "http://example.test/%zz",
            "http://example.test\\evil/desc.xml",
            "file:///desc.xml",
            "http://example.test/a b.xml",
            "http://",
        ] {
            assert_eq!(
                validate_location(url).unwrap_err().kind,
                UpnpErrorKind::InvalidUrl,
                "{url}"
            );
        }
    }

    #[test]
    fn discovered_devices_are_unique_and_capped() {
        let mut devices = Vec::new();
        let mut seen = HashSet::new();
        for index in 0..MAX_DEVICES {
            let device = DiscoveredDevice {
                location: format!("http://192.0.2.{index}/desc.xml"),
                usn: format!("uuid:{index}"),
                search_target: SearchTarget::All.urn().into(),
            };
            assert!(push_device(
                &mut devices,
                &mut seen,
                device,
                SearchTarget::All
            ));
        }
        let overflow = DiscoveredDevice {
            location: "http://192.0.2.99/desc.xml".into(),
            usn: "uuid:overflow".into(),
            search_target: SearchTarget::All.urn().into(),
        };
        assert!(!push_device(
            &mut devices,
            &mut seen,
            overflow,
            SearchTarget::All
        ));
        assert_eq!(devices.len(), MAX_DEVICES);
        assert_eq!(seen.len(), MAX_DEVICES);
    }

    #[test]
    fn device_description_extracts_fields_and_rejects_bad_documents() {
        let info = parse_device_description(DESCRIPTION).expect("valid description");
        assert_eq!(info.friendly_name, "Living Room");
        assert_eq!(info.udn, "uuid:abc");
        assert_eq!(
            info.device_type,
            "urn:schemas-upnp-org:device:MediaServer:1"
        );
        assert_eq!(info.url_base.as_deref(), Some("http://192.0.2.10:80/"));

        assert_eq!(
            parse_device_description("<root><device/></root>")
                .unwrap_err()
                .kind,
            UpnpErrorKind::InvalidDescription
        );
        assert_eq!(
            parse_device_description("<root><broken>").unwrap_err().kind,
            UpnpErrorKind::InvalidDescription
        );
    }

    #[test]
    fn logs_and_display_never_expose_urls_or_credentials() {
        let device = DiscoveredDevice {
            location: "http://user:secret@192.0.2.10/x?token=abc".to_owned(),
            usn: "uuid:abc::urn:schemas-upnp-org:device:MediaServer:1".to_owned(),
            search_target: SearchTarget::MediaServer.urn().to_owned(),
        };
        for shown in [format!("{device}"), format!("{device:?}")] {
            assert!(!shown.contains("user:secret"));
            assert!(!shown.contains("token=abc"));
            assert!(!shown.contains("/x?"));
            assert!(shown.contains("<invalid device URL>"));
        }
        assert_eq!(redacted_url("http://user:secret"), "<invalid device URL>");
        let info = parse_device_description(&DESCRIPTION.replace(
            "http://192.0.2.10:80/",
            "http://192.0.2.10:80/?token=secret",
        ))
        .unwrap();
        for shown in [format!("{info}"), format!("{info:?}")] {
            assert!(!shown.contains("token=secret"));
        }
    }

    #[test]
    fn media_server_target_matches_versioned_and_all_responses() {
        assert!(matches_target(
            "URN:SCHEMAS-UPNP-ORG:DEVICE:MEDIASERVER:2",
            SearchTarget::MediaServer
        ));
        assert!(matches_target("ssdp:all", SearchTarget::MediaServer));
        assert!(matches_target("upnp:rootdevice", SearchTarget::All));
        assert!(!matches_target(
            "upnp:rootdevice",
            SearchTarget::MediaServer
        ));
    }

    #[test]
    fn controller_binds_a_local_socket_and_bounds_the_timeout() {
        let controller = UpnpController::new(Duration::from_secs(60)).expect("local UDP bind");
        assert_eq!(controller.timeout, MAX_DISCOVERY);
        assert!(controller.socket.local_addr().is_ok());
    }
}

//! Bounded fetch of a UPnP device description from an SSDP-discovered LOCATION.
//!
//! The caller supplies a URL already validated by [`net_upnp::validate_location`]
//! and, when known, the SSDP peer address. A pinned request connects to that
//! address instead of resolving the URL host again. No redirects, proxies or
//! custom headers are used, and the body is capped before XML parsing.

use std::fmt;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use crate::net_upnp::{self, DeviceDescription, UpnpError};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_BODY: usize = 256 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_HEADER_LEN: usize = 4096;
const MAX_HEADER_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchErrorKind {
    InvalidUrl,
    Transport,
    Timeout,
    Redirect,
    Protocol,
    TooLarge,
    InvalidDescription,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FetchError {
    pub kind: FetchErrorKind,
    /// Generic, never includes the LOCATION or response contents.
    pub message: &'static str,
}

impl FetchError {
    fn new(kind: FetchErrorKind, message: &'static str) -> Self {
        Self { kind, message }
    }
}

impl From<UpnpError> for FetchError {
    fn from(error: UpnpError) -> Self {
        match error.kind {
            net_upnp::UpnpErrorKind::InvalidUrl => {
                Self::new(FetchErrorKind::InvalidUrl, "unsafe UPnP URL")
            }
            net_upnp::UpnpErrorKind::InvalidDescription => Self::new(
                FetchErrorKind::InvalidDescription,
                "invalid device description",
            ),
            _ => Self::new(FetchErrorKind::Protocol, "invalid UPnP discovery data"),
        }
    }
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for FetchError {}

/// One description request. `peer` is the SSDP source address, when available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DescriptionRequest<'a> {
    pub location: &'a str,
    pub peer: Option<SocketAddr>,
}

/// Headers and body returned by a single, unredirected GET.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescriptionResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Small seam so tests can supply canned responses without sockets.
pub trait DescriptionTransport {
    /// Must honour `deadline`, refuse redirects and proxies, request identity
    /// encoding, and connect to `request.peer` rather than DNS when it is set.
    fn get(
        &self,
        request: &DescriptionRequest<'_>,
        deadline: Instant,
    ) -> Result<DescriptionResponse, FetchError>;
}

/// Fetch and validate one device description. `URLBase` is validated but never
/// fetched: all subsequent URLs stay with the caller.
pub fn fetch_description<T: DescriptionTransport + ?Sized>(
    request: &DescriptionRequest<'_>,
    transport: &T,
) -> Result<DeviceDescription, FetchError> {
    fetch_at(request, transport, Instant::now() + TOTAL_TIMEOUT)
}

fn fetch_at<T: DescriptionTransport + ?Sized>(
    request: &DescriptionRequest<'_>,
    transport: &T,
    deadline: Instant,
) -> Result<DeviceDescription, FetchError> {
    let timed_out = || FetchError::new(FetchErrorKind::Timeout, "UPnP description fetch timed out");
    if Instant::now() >= deadline {
        return Err(timed_out());
    }
    net_upnp::validate_location(request.location)?;
    check_peer(request)?;

    let response = transport.get(request, deadline)?;
    if Instant::now() >= deadline {
        return Err(timed_out());
    }
    if (300..400).contains(&response.status) {
        return Err(FetchError::new(
            FetchErrorKind::Redirect,
            "UPnP description fetch refused a redirect",
        ));
    }
    if !(200..300).contains(&response.status) {
        return Err(FetchError::new(
            FetchErrorKind::Protocol,
            "UPnP description response was not successful",
        ));
    }
    check_headers(&response.headers)?;
    if response.body.len() > MAX_BODY {
        return Err(FetchError::new(
            FetchErrorKind::TooLarge,
            "UPnP device description is too large",
        ));
    }
    let xml = std::str::from_utf8(&response.body).map_err(|_| {
        FetchError::new(
            FetchErrorKind::InvalidDescription,
            "UPnP device description is not UTF-8",
        )
    })?;
    let description = net_upnp::parse_device_description(xml)?;
    if let Some(base) = &description.url_base {
        net_upnp::validate_location(base)?;
    }
    Ok(description)
}

/// A literal-IP LOCATION must name the SSDP peer. Hostnames stay pinned via the
/// transport's resolver, with Host/SNI still taken from the LOCATION.
fn check_peer(request: &DescriptionRequest<'_>) -> Result<(), FetchError> {
    let Some(peer) = request.peer else {
        return Ok(());
    };
    let rest = request
        .location
        .split_once("://")
        .map(|(_, rest)| rest)
        .ok_or_else(|| FetchError::new(FetchErrorKind::InvalidUrl, "unsafe UPnP URL"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority
        .strip_prefix('[')
        .and_then(|tail| tail.split_once(']'))
        .map(|(host, _)| host)
        .unwrap_or_else(|| {
            authority
                .rsplit_once(':')
                .map(|(host, _)| host)
                .unwrap_or(authority)
        });
    if let Ok(ip) = host.parse::<IpAddr>() {
        if ip != peer.ip() {
            return Err(FetchError::new(
                FetchErrorKind::InvalidUrl,
                "UPnP LOCATION host does not match the SSDP peer",
            ));
        }
    }
    Ok(())
}

fn check_headers(headers: &[(String, String)]) -> Result<(), FetchError> {
    let large = || {
        FetchError::new(
            FetchErrorKind::Protocol,
            "UPnP description response headers are too large",
        )
    };
    if headers.len() > MAX_HEADERS {
        return Err(large());
    }
    let mut total = 0;
    let mut xml_type = false;
    for (name, value) in headers {
        total += name.len() + value.len();
        if total > MAX_HEADER_BYTES || name.len() > MAX_HEADER_LEN || value.len() > MAX_HEADER_LEN {
            return Err(large());
        }
        match name.to_ascii_lowercase().as_str() {
            "content-type" => {
                let media = value.split(';').next().unwrap_or_default().trim();
                if !media.eq_ignore_ascii_case("text/xml")
                    && !media.eq_ignore_ascii_case("application/xml")
                    && !media.to_ascii_lowercase().ends_with("+xml")
                {
                    return Err(FetchError::new(
                        FetchErrorKind::Protocol,
                        "UPnP description response is not XML",
                    ));
                }
                xml_type = true;
            }
            "content-encoding" => {
                if !value.trim().eq_ignore_ascii_case("identity") {
                    return Err(FetchError::new(
                        FetchErrorKind::Protocol,
                        "UPnP description response must use identity encoding",
                    ));
                }
            }
            "content-length"
                if value
                    .trim()
                    .parse::<usize>()
                    .is_ok_and(|len| len > MAX_BODY) =>
            {
                return Err(FetchError::new(
                    FetchErrorKind::TooLarge,
                    "UPnP device description is too large",
                ));
            }
            "content-length" => {}
            _ => {}
        }
    }
    if !xml_type {
        return Err(FetchError::new(
            FetchErrorKind::Protocol,
            "UPnP description response has no XML content type",
        ));
    }
    Ok(())
}

#[derive(Debug)]
struct PinnedResolver(SocketAddr);

impl ureq::unversioned::resolver::Resolver for PinnedResolver {
    fn resolve(
        &self,
        _uri: &ureq::http::Uri,
        _config: &ureq::config::Config,
        _timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let mut addresses = ureq::unversioned::resolver::ResolvedSocketAddrs::from_fn(|_| self.0);
        addresses.push(self.0);
        Ok(addresses)
    }
}

/// The real, single-request transport.
#[derive(Debug, Default)]
pub struct UreqTransport;

impl DescriptionTransport for UreqTransport {
    fn get(
        &self,
        request: &DescriptionRequest<'_>,
        deadline: Instant,
    ) -> Result<DescriptionResponse, FetchError> {
        let timed_out =
            || FetchError::new(FetchErrorKind::Timeout, "UPnP description fetch timed out");
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or_else(timed_out)?;
        let config = ureq::config::Config::builder()
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(remaining))
            .max_redirects(0)
            .max_redirects_will_error(true)
            .http_status_as_error(false)
            .proxy(None)
            .accept_encoding("identity")
            .build();
        let agent = match request.peer {
            Some(peer) => ureq::Agent::with_parts(
                config,
                ureq::unversioned::transport::DefaultConnector::default(),
                PinnedResolver(peer),
            ),
            None => ureq::Agent::new_with_config(config),
        };
        let mut response = agent.get(request.location).call().map_err(map_ureq_error)?;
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
                return Err(timed_out());
            }
            let room = (MAX_BODY + 1 - body.len()).min(buffer.len());
            match reader.read(&mut buffer[..room]) {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&buffer[..n]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    return Err(FetchError::new(
                        FetchErrorKind::Transport,
                        "could not read the UPnP device description",
                    ))
                }
            }
        }
        Ok(DescriptionResponse {
            status,
            headers,
            body,
        })
    }
}

fn map_ureq_error(error: ureq::Error) -> FetchError {
    match error {
        ureq::Error::Timeout(_) => {
            FetchError::new(FetchErrorKind::Timeout, "UPnP description fetch timed out")
        }
        ureq::Error::TooManyRedirects => FetchError::new(
            FetchErrorKind::Redirect,
            "UPnP description fetch refused a redirect",
        ),
        ureq::Error::LargeResponseHeader(..) => FetchError::new(
            FetchErrorKind::Protocol,
            "UPnP description response headers are too large",
        ),
        ureq::Error::BadUri(_) => FetchError::new(FetchErrorKind::InvalidUrl, "unsafe UPnP URL"),
        _ => FetchError::new(
            FetchErrorKind::Transport,
            "could not fetch the UPnP device description",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCATION: &str = "http://192.0.2.10:80/desc.xml";
    const DESCRIPTION: &str = "<?xml version=\"1.0\"?><root xmlns=\"urn:schemas-upnp-org:device-1-0\"><URLBase>http://192.0.2.10:80/</URLBase><device><deviceType>urn:schemas-upnp-org:device:MediaServer:1</deviceType><friendlyName>Living Room</friendlyName><UDN>uuid:abc</UDN></device></root>";

    #[derive(Default)]
    struct FakeTransport {
        calls: std::cell::Cell<usize>,
        seen: std::cell::RefCell<Vec<(String, Option<SocketAddr>)>>,
        response: Option<DescriptionResponse>,
        error: Option<FetchError>,
    }

    impl FakeTransport {
        fn ok(body: &str) -> Self {
            Self {
                response: Some(DescriptionResponse {
                    status: 200,
                    headers: vec![("content-type".into(), "text/xml; charset=utf-8".into())],
                    body: body.as_bytes().to_vec(),
                }),
                ..Self::default()
            }
        }
    }

    impl DescriptionTransport for FakeTransport {
        fn get(
            &self,
            request: &DescriptionRequest<'_>,
            _deadline: Instant,
        ) -> Result<DescriptionResponse, FetchError> {
            self.calls.set(self.calls.get() + 1);
            self.seen
                .borrow_mut()
                .push((request.location.into(), request.peer));
            self.error.map(Err).unwrap_or_else(|| {
                self.response
                    .clone()
                    .ok_or_else(|| FetchError::new(FetchErrorKind::Transport, "no canned response"))
            })
        }
    }

    fn request(location: &str) -> DescriptionRequest<'_> {
        DescriptionRequest {
            location,
            peer: Some("192.0.2.10:80".parse().unwrap()),
        }
    }

    #[test]
    fn success_parses_description_and_never_refetches_url_base() {
        let transport = FakeTransport::ok(DESCRIPTION);
        let info = fetch_description(&request(LOCATION), &transport).expect("valid description");
        assert_eq!(info.friendly_name, "Living Room");
        assert_eq!(info.url_base.as_deref(), Some("http://192.0.2.10:80/"));
        assert_eq!(transport.calls.get(), 1);
    }

    #[test]
    fn wrong_host_location_is_rejected_before_any_request() {
        let transport = FakeTransport::ok(DESCRIPTION);
        let error = fetch_description(
            &DescriptionRequest {
                location: "http://198.51.100.7/desc.xml",
                peer: Some("192.0.2.10:80".parse().unwrap()),
            },
            &transport,
        )
        .unwrap_err();
        assert_eq!(error.kind, FetchErrorKind::InvalidUrl);
        assert_eq!(transport.calls.get(), 0);
    }

    #[test]
    fn redirect_is_refused() {
        let mut transport = FakeTransport::ok(DESCRIPTION);
        transport.response = Some(DescriptionResponse {
            status: 302,
            headers: vec![
                ("content-type".into(), "text/xml".into()),
                ("location".into(), "http://192.0.2.99/desc.xml".into()),
            ],
            body: Vec::new(),
        });
        assert_eq!(
            fetch_description(&request(LOCATION), &transport)
                .unwrap_err()
                .kind,
            FetchErrorKind::Redirect
        );
    }

    #[test]
    fn oversized_body_and_content_length_are_refused() {
        let mut transport = FakeTransport::ok(&"x".repeat(MAX_BODY + 1));
        assert_eq!(
            fetch_description(&request(LOCATION), &transport)
                .unwrap_err()
                .kind,
            FetchErrorKind::TooLarge
        );
        transport = FakeTransport::ok(DESCRIPTION);
        transport
            .response
            .as_mut()
            .unwrap()
            .headers
            .push(("content-length".into(), (MAX_BODY + 1).to_string()));
        assert_eq!(
            fetch_description(&request(LOCATION), &transport)
                .unwrap_err()
                .kind,
            FetchErrorKind::TooLarge
        );
    }

    #[test]
    fn slow_or_expired_fetch_times_out() {
        let mut transport = FakeTransport::ok(DESCRIPTION);
        transport.error = Some(FetchError::new(
            FetchErrorKind::Timeout,
            "UPnP description fetch timed out",
        ));
        assert_eq!(
            fetch_description(&request(LOCATION), &transport)
                .unwrap_err()
                .kind,
            FetchErrorKind::Timeout
        );
        let transport = FakeTransport::ok(DESCRIPTION);
        assert_eq!(
            fetch_at(
                &request(LOCATION),
                &transport,
                Instant::now().checked_sub(Duration::from_secs(1)).unwrap(),
            )
            .unwrap_err()
            .kind,
            FetchErrorKind::Timeout
        );
        assert_eq!(transport.calls.get(), 0);
    }

    #[test]
    fn non_xml_content_type_and_malformed_xml_are_refused() {
        let mut transport = FakeTransport::ok(DESCRIPTION);
        transport.response.as_mut().unwrap().headers[0].1 = "text/html".into();
        assert_eq!(
            fetch_description(&request(LOCATION), &transport)
                .unwrap_err()
                .kind,
            FetchErrorKind::Protocol
        );
        let transport = FakeTransport::ok("<root><broken>");
        assert_eq!(
            fetch_description(&request(LOCATION), &transport)
                .unwrap_err()
                .kind,
            FetchErrorKind::InvalidDescription
        );
    }

    #[test]
    fn credentials_in_location_are_refused_by_net_upnp() {
        let transport = FakeTransport::ok(DESCRIPTION);
        let error = fetch_description(&request("http://user:pass@192.0.2.10/desc.xml"), &transport)
            .unwrap_err();
        assert_eq!(error.kind, FetchErrorKind::InvalidUrl);
        assert_eq!(transport.calls.get(), 0);
    }

    #[test]
    fn url_base_is_validated_but_not_followed() {
        let transport = FakeTransport::ok(
            &DESCRIPTION.replace("http://192.0.2.10:80/", "http://user:pass@192.0.2.99/"),
        );
        assert_eq!(
            fetch_description(&request(LOCATION), &transport)
                .unwrap_err()
                .kind,
            FetchErrorKind::InvalidUrl
        );
        assert_eq!(transport.calls.get(), 1);
    }

    #[test]
    fn peer_is_passed_to_the_transport_for_pinning() {
        let transport = FakeTransport::ok(DESCRIPTION);
        let peer = "192.0.2.10:1900".parse().unwrap();
        fetch_description(
            &DescriptionRequest {
                location: LOCATION,
                peer: Some(peer),
            },
            &transport,
        )
        .expect("valid description");
        assert_eq!(
            transport.seen.borrow().as_slice(),
            &[(LOCATION.to_owned(), Some(peer))]
        );
    }

    #[test]
    fn oversized_headers_and_compressed_encoding_are_refused() {
        let mut transport = FakeTransport::ok(DESCRIPTION);
        transport
            .response
            .as_mut()
            .unwrap()
            .headers
            .push(("x-large".into(), "a".repeat(MAX_HEADER_BYTES)));
        assert_eq!(
            fetch_description(&request(LOCATION), &transport)
                .unwrap_err()
                .kind,
            FetchErrorKind::Protocol
        );
        let mut transport = FakeTransport::ok(DESCRIPTION);
        transport
            .response
            .as_mut()
            .unwrap()
            .headers
            .push(("content-encoding".into(), "gzip".into()));
        assert_eq!(
            fetch_description(&request(LOCATION), &transport)
                .unwrap_err()
                .kind,
            FetchErrorKind::Protocol
        );
    }
}

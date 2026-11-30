//! Validation and safe display for RTSP, RTMP, RTP, and UDP media URLs.

use std::borrow::Cow;
use std::fmt;
use std::net::{IpAddr, Ipv6Addr};
use std::path::Path;

const MAX_URL_LEN: usize = 16 * 1024;
const URL_PREFIXES: [&[u8]; 6] = [
    b"rtsp://",
    b"rtsps://",
    b"rtmp://",
    b"rtmps://",
    b"rtp://",
    b"udp://",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Rtsp,
    Rtsps,
    Rtmp,
    Rtmps,
    Rtp,
    Udp,
}

impl Protocol {
    const ALL: [Self; 6] = [
        Self::Rtsp,
        Self::Rtsps,
        Self::Rtmp,
        Self::Rtmps,
        Self::Rtp,
        Self::Udp,
    ];

    pub fn from_scheme(scheme: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|protocol| scheme.eq_ignore_ascii_case(protocol.scheme()))
    }

    pub fn scheme(self) -> &'static str {
        match self {
            Self::Rtsp => "rtsp",
            Self::Rtsps => "rtsps",
            Self::Rtmp => "rtmp",
            Self::Rtmps => "rtmps",
            Self::Rtp => "rtp",
            Self::Udp => "udp",
        }
    }

    pub fn default_port(self) -> Option<u16> {
        match self {
            Self::Rtsp => Some(554),
            Self::Rtsps => Some(322),
            Self::Rtmp => Some(1935),
            Self::Rtmps => Some(443),
            Self::Rtp | Self::Udp => None,
        }
    }

    pub fn is_rtsp(self) -> bool {
        matches!(self, Self::Rtsp | Self::Rtsps)
    }

    pub fn is_rtmp(self) -> bool {
        matches!(self, Self::Rtmp | Self::Rtmps)
    }

    pub fn is_udp(self) -> bool {
        matches!(self, Self::Rtp | Self::Udp)
    }

    pub fn is_secure(self) -> bool {
        matches!(self, Self::Rtsps | Self::Rtmps)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetUrlErrorKind {
    UnsupportedScheme,
    InvalidUrl,
    MissingHost,
    InvalidHost,
    InvalidPort,
    MissingPort,
    InvalidPath,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetUrlError {
    pub kind: NetUrlErrorKind,
    message: &'static str,
}

impl NetUrlError {
    fn new(kind: NetUrlErrorKind, message: &'static str) -> Self {
        Self { kind, message }
    }
}

impl fmt::Display for NetUrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for NetUrlError {}

#[derive(Clone, Copy)]
pub struct NetUrl<'a> {
    protocol: Protocol,
    endpoint: Endpoint<'a>,
    has_userinfo: bool,
    has_query: bool,
    has_fragment: bool,
}

impl<'a> NetUrl<'a> {
    pub fn parse(url: &'a str) -> Result<Self, NetUrlError> {
        if url.is_empty()
            || url.len() > MAX_URL_LEN
            || url.chars().any(|ch| ch.is_control() || ch.is_whitespace())
            || url.contains('\\')
        {
            return Err(NetUrlError::new(
                NetUrlErrorKind::InvalidUrl,
                "invalid network media URL: use a URL without whitespace, control characters, or backslashes",
            ));
        }
        let (scheme, rest) = url.split_once("://").ok_or(NetUrlError::new(
            NetUrlErrorKind::UnsupportedScheme,
            "unsupported media URL: expected rtsp://, rtsps://, rtmp://, rtmps://, rtp://, or udp://",
        ))?;
        let protocol = Protocol::from_scheme(scheme).ok_or(NetUrlError::new(
            NetUrlErrorKind::UnsupportedScheme,
            "unsupported media URL: expected rtsp://, rtsps://, rtmp://, rtmps://, rtp://, or udp://",
        ))?;
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        let (userinfo, host_port) = match authority.rsplit_once('@') {
            Some((userinfo, host_port)) => {
                if userinfo.is_empty()
                    || userinfo.contains('@')
                    || !valid_percent_encoding(userinfo)
                {
                    return Err(NetUrlError::new(
                        NetUrlErrorKind::InvalidUrl,
                        "invalid network media URL: malformed userinfo",
                    ));
                }
                (true, host_port)
            }
            None => (false, authority),
        };
        let endpoint = parse_endpoint(host_port)?;
        if endpoint.port.is_none() && protocol.default_port().is_none() {
            return Err(NetUrlError::new(
                NetUrlErrorKind::MissingPort,
                "invalid RTP/UDP media URL: a destination port is required",
            ));
        }

        let suffix = &rest[authority_end..];
        let path_end = suffix.find(['?', '#']).unwrap_or(suffix.len());
        let path = &suffix[..path_end];
        if !valid_percent_encoding(suffix) || suffix.matches('#').count() > 1 {
            return Err(NetUrlError::new(
                NetUrlErrorKind::InvalidPath,
                "invalid network media URL: malformed path, query, or fragment encoding",
            ));
        }
        if (protocol.is_rtsp() && path.is_empty())
            || (protocol.is_udp() && !path.is_empty() && path != "/")
        {
            return Err(NetUrlError::new(
                NetUrlErrorKind::InvalidPath,
                "invalid network media URL: RTSP requires a path and RTP/UDP URLs cannot contain a media path",
            ));
        }

        Ok(Self {
            protocol,
            endpoint,
            has_userinfo: userinfo,
            has_query: suffix.as_bytes().get(path_end) == Some(&b'?'),
            has_fragment: suffix.contains('#'),
        })
    }

    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    pub fn host(&self) -> &'a str {
        self.endpoint.host
    }

    pub fn port(&self) -> Option<u16> {
        self.endpoint.port
    }

    pub fn effective_port(&self) -> u16 {
        self.endpoint
            .port
            .or(self.protocol.default_port())
            .expect("validated RTP/UDP URLs have an explicit port")
    }

    pub fn has_credentials(&self) -> bool {
        self.has_userinfo
    }

    pub fn has_query(&self) -> bool {
        self.has_query
    }

    pub fn has_fragment(&self) -> bool {
        self.has_fragment
    }

    pub fn redacted(&self) -> String {
        let sensitive_suffix = if self.has_query || self.has_fragment {
            "?<redacted>"
        } else {
            ""
        };
        format!("{}/…{sensitive_suffix}", self.authority())
    }

    fn authority(&self) -> String {
        format!("{}://{}", self.protocol.scheme(), self.endpoint)
    }
}

impl fmt::Debug for NetUrl<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("NetUrl").field(&self.redacted()).finish()
    }
}

impl fmt::Display for NetUrl<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.redacted())
    }
}

#[derive(Clone, Copy)]
struct Endpoint<'a> {
    host: &'a str,
    host_is_ipv6: bool,
    port: Option<u16>,
}

fn parse_endpoint(host_port: &str) -> Result<Endpoint<'_>, NetUrlError> {
    if host_port.is_empty() {
        return Err(NetUrlError::new(
            NetUrlErrorKind::MissingHost,
            "invalid network media URL: the host is missing",
        ));
    }
    if let Some(rest) = host_port.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return Err(NetUrlError::new(
                NetUrlErrorKind::InvalidHost,
                "invalid network media URL: malformed IPv6 host",
            ));
        };
        let host = &rest[..end];
        if !valid_ipv6_literal(host) {
            return Err(NetUrlError::new(
                NetUrlErrorKind::InvalidHost,
                "invalid network media URL: malformed IPv6 host",
            ));
        }
        let suffix = &rest[end + 1..];
        let port = if suffix.is_empty() {
            None
        } else {
            Some(parse_port(suffix.strip_prefix(':').unwrap_or_default())?)
        };
        return Ok(Endpoint {
            host,
            host_is_ipv6: true,
            port,
        });
    }

    if host_port.matches(':').count() > 1 {
        return Err(NetUrlError::new(
            NetUrlErrorKind::InvalidHost,
            "invalid network media URL: IPv6 addresses must be enclosed in brackets",
        ));
    }
    let (host, port) = match host_port.split_once(':') {
        Some((host, port)) => (host, Some(parse_port(port)?)),
        None => (host_port, None),
    };
    if !valid_host(host) {
        return Err(NetUrlError::new(
            NetUrlErrorKind::InvalidHost,
            "invalid network media URL: use an ASCII hostname, IPv4 address, or bracketed IPv6 address",
        ));
    }
    Ok(Endpoint {
        host,
        host_is_ipv6: false,
        port,
    })
}

fn parse_port(port: &str) -> Result<u16, NetUrlError> {
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(NetUrlError::new(
            NetUrlErrorKind::InvalidPort,
            "invalid network media URL: the port must be an integer from 1 to 65535",
        ));
    }
    port.parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or(NetUrlError::new(
            NetUrlErrorKind::InvalidPort,
            "invalid network media URL: the port must be an integer from 1 to 65535",
        ))
}

fn valid_host(host: &str) -> bool {
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    if name.is_empty()
        || name.len() > 253
        || (name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
            && name.parse::<IpAddr>().is_err())
    {
        return false;
    }
    name.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            && label.as_bytes()[0].is_ascii_alphanumeric()
            && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
    })
}

fn valid_ipv6_literal(host: &str) -> bool {
    let (address, zone) = match host.split_once("%25") {
        Some((address, zone)) => (
            address,
            !zone.is_empty()
                && zone.len() <= 64
                && zone
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._~-".contains(&byte)),
        ),
        None => (host, true),
    };
    zone && address.parse::<Ipv6Addr>().is_ok()
}

fn valid_percent_encoding(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let Some([high, low]) = bytes.get(index + 1..index + 3) else {
                return false;
            };
            let (Some(high), Some(low)) = (
                char::from(*high).to_digit(16),
                char::from(*low).to_digit(16),
            ) else {
                return false;
            };
            let value = (high << 4) | low;
            if value < 0x20 || value == 0x7f {
                return false;
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    true
}

pub fn classify(url: &str) -> Option<Protocol> {
    let (scheme, _) = url.split_once("://")?;
    Protocol::from_scheme(scheme)
}

pub fn is_net_url(path: &Path) -> bool {
    path.to_str().is_some_and(|url| classify(url).is_some())
}

/// Removes userinfo, path, query, and fragment before a URL reaches UI text or logs.
pub fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "<invalid media URL>".to_owned();
    };
    let Some(protocol) = Protocol::from_scheme(scheme) else {
        return "<invalid media URL>".to_owned();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let (host_port, valid_userinfo) = match authority.rsplit_once('@') {
        Some((userinfo, host_port)) => (
            host_port,
            !userinfo.is_empty() && !userinfo.contains('@') && valid_percent_encoding(userinfo),
        ),
        None => (authority, true),
    };
    let display = if valid_userinfo {
        parse_endpoint(host_port)
            .map(|endpoint| endpoint.to_string())
            .unwrap_or_else(|_| "<invalid>".to_owned())
    } else {
        "<invalid>".to_owned()
    };
    let suffix = &rest[authority_end..];
    let sensitive_suffix = if suffix.contains(['?', '#']) {
        "?<redacted>"
    } else {
        ""
    };
    format!("{}://{display}/…{sensitive_suffix}", protocol.scheme())
}

impl fmt::Display for Endpoint<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.host_is_ipv6 {
            write!(f, "[{}]", self.host)?;
        } else {
            f.write_str(self.host)?;
        }
        if let Some(port) = self.port {
            write!(f, ":{port}")?;
        }
        Ok(())
    }
}

pub fn redact_urls_in_text(text: &str) -> Cow<'_, str> {
    if next_url_offset(text).is_none() {
        return Cow::Borrowed(text);
    }
    let mut cursor = 0;
    let mut output = String::with_capacity(text.len());
    while let Some(relative) = next_url_offset(&text[cursor..]) {
        let start = cursor + relative;
        output.push_str(&text[cursor..start]);
        let rest = &text[start..];
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        output.push_str(&redact_url(&rest[..end]));
        cursor = start + end;
    }
    output.push_str(&text[cursor..]);
    Cow::Owned(output)
}

fn next_url_offset(text: &str) -> Option<usize> {
    URL_PREFIXES
        .iter()
        .filter_map(|prefix| {
            text.as_bytes()
                .windows(prefix.len())
                .position(|window| window.eq_ignore_ascii_case(prefix))
        })
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_supported_schemes_case_insensitively() {
        for (url, expected) in [
            ("rtsp://camera.test/live", Protocol::Rtsp),
            ("RTSPS://camera.test/live", Protocol::Rtsps),
            ("rTmP://media.test/live", Protocol::Rtmp),
            ("rtmps://media.test/live", Protocol::Rtmps),
            ("rtp://239.0.0.1:5004", Protocol::Rtp),
            ("UDP://239.0.0.1:5004", Protocol::Udp),
        ] {
            assert_eq!(classify(url), Some(expected));
            assert_eq!(
                expected.is_rtsp(),
                matches!(expected, Protocol::Rtsp | Protocol::Rtsps)
            );
            assert_eq!(
                expected.is_rtmp(),
                matches!(expected, Protocol::Rtmp | Protocol::Rtmps)
            );
            assert_eq!(
                expected.is_udp(),
                matches!(expected, Protocol::Rtp | Protocol::Udp)
            );
            assert_eq!(
                expected.is_secure(),
                matches!(expected, Protocol::Rtsps | Protocol::Rtmps)
            );
            assert!(is_net_url(Path::new(url)));
        }
        for url in [
            "https://camera.test/live",
            "file:///media.mp4",
            "C:\\media\\video.mp4",
            "rtsp:camera.test/live",
        ] {
            assert_eq!(classify(url), None);
            assert!(!is_net_url(Path::new(url)));
        }
    }

    #[test]
    fn parses_valid_urls_and_protocol_defaults() {
        for (url, protocol, host, port) in [
            (
                "rtsp://camera.test/live",
                Protocol::Rtsp,
                "camera.test",
                554,
            ),
            (
                "rtsps://camera.test/live",
                Protocol::Rtsps,
                "camera.test",
                322,
            ),
            (
                "rtsps://[2001:db8::1]/live",
                Protocol::Rtsps,
                "2001:db8::1",
                322,
            ),
            ("rtmp://media.test/live", Protocol::Rtmp, "media.test", 1935),
            (
                "rtmps://media.test/live",
                Protocol::Rtmps,
                "media.test",
                443,
            ),
            ("rtp://239.0.0.1:5004", Protocol::Rtp, "239.0.0.1", 5004),
            ("udp://239.0.0.1:5004", Protocol::Udp, "239.0.0.1", 5004),
        ] {
            let parsed = NetUrl::parse(url).expect(url);
            assert_eq!(parsed.protocol(), protocol);
            assert_eq!(parsed.host(), host);
            assert_eq!(parsed.effective_port(), port);
            assert_eq!(
                parsed.port(),
                protocol.default_port().is_none().then_some(port)
            );
        }
        for url in [
            "rtsp://camera.test:8554/live",
            "rtsp://camera.test:08554/live",
        ] {
            let explicit = NetUrl::parse(url).unwrap();
            assert_eq!(explicit.port(), Some(8554));
            assert_eq!(explicit.effective_port(), 8554);
        }
    }

    #[test]
    fn rtp_and_udp_require_destination_ports() {
        for url in ["rtp://239.0.0.1", "udp://[2001:db8::1]"] {
            let error = NetUrl::parse(url).unwrap_err();
            assert_eq!(error.kind, NetUrlErrorKind::MissingPort);
        }
    }

    #[test]
    fn credentials_are_accepted_without_appearing_in_display_or_debug() {
        let parsed =
            NetUrl::parse("rtsp://user:p%40ss@camera.test:8554/live?token=secret#private").unwrap();
        assert!(parsed.has_credentials());
        assert!(parsed.has_query());
        assert!(parsed.has_fragment());
        assert_eq!(parsed.redacted(), "rtsp://camera.test:8554/…?<redacted>");
        assert_eq!(format!("{parsed}"), parsed.redacted());
        let debug = format!("{parsed:?}");
        assert!(!debug.contains("user"));
        assert!(!debug.contains("p%40ss"));
        assert!(!debug.contains("secret"));
        assert!(!debug.contains("private"));

        let fragment = NetUrl::parse("rtsp://camera.test/live#part?not-a-query").unwrap();
        assert!(!fragment.has_query());
        assert!(fragment.has_fragment());
    }

    #[test]
    fn accepts_ipv4_ipv6_and_scoped_ipv6_hosts() {
        for (url, host, display) in [
            (
                "rtsp://192.0.2.10/live",
                "192.0.2.10",
                "rtsp://192.0.2.10/…",
            ),
            (
                "rtsp://[2001:db8::10]:8554/live",
                "2001:db8::10",
                "rtsp://[2001:db8::10]:8554/…",
            ),
            (
                "udp://[fe80::1%25eth0]:5004",
                "fe80::1%25eth0",
                "udp://[fe80::1%25eth0]:5004/…",
            ),
        ] {
            let parsed = NetUrl::parse(url).unwrap();
            assert_eq!(parsed.host(), host);
            assert_eq!(parsed.redacted(), display);
        }
    }

    #[test]
    fn rejects_invalid_urls_without_echoing_their_contents() {
        for url in [
            "",
            "rtsp:camera.test/live",
            "ftp://camera.test/live",
            "rtsp://",
            "rtsp://user:password@/live",
            "rtsp://camera.test",
            "rtsp://camera.test:/live",
            "rtsp://camera.test:0/live",
            "rtsp://camera.test:65536/live",
            "rtsp://camera.test:+554/live",
            "rtsp://camera.test:http/live",
            "rtsp://::1/live",
            "rtsp://[2001:db8::1/live",
            "rtsp://[127.0.0.1]/live",
            "rtsp://[fe80::1%25]/live",
            "rtsp://-camera.test/live",
            "rtsp://camera..test/live",
            "rtsp://256.0.0.1/live",
            "rtsp://camera.test/live stream",
            "rtsp://camera.test/live\n",
            "rtsp://camera.test\\live",
            "rtsp://camera.test/live%",
            "rtsp://camera.test/live%0G",
            "rtsp://camera.test/live%0d%0a",
            "rtsp://camera.test/live%1f",
            "rtsp://camera.test/live%7F",
            "rtsp://user@@camera.test/live",
            "rtsp://@camera.test/live",
            "rtp://239.0.0.1:5004/media",
            "udp://239.0.0.1:5004/media",
        ] {
            let error = NetUrl::parse(url).expect_err(url);
            assert!(!error.to_string().contains("password"), "{url}");
            assert!(!error.to_string().contains("camera.test"), "{url}");
        }
    }

    #[test]
    fn redaction_hides_userinfo_paths_queries_and_fragments() {
        for (url, expected) in [
            (
                "RTSP://user:password@camera.test:8554/private/live?token=secret#part",
                "rtsp://camera.test:8554/…?<redacted>",
            ),
            ("rtmp://user@media.test/app/private", "rtmp://media.test/…"),
            (
                "rtp://[2001:db8::1]:5004?token=secret",
                "rtp://[2001:db8::1]:5004/…?<redacted>",
            ),
            (
                "rtsps://camera.test/live#token=secret",
                "rtsps://camera.test/…?<redacted>",
            ),
            ("rtsp://user:password@", "rtsp://<invalid>/…"),
            ("rtsp://user:password@extra@", "rtsp://<invalid>/…"),
            (
                "rtsp://user:pass%0dword@camera.test/live",
                "rtsp://<invalid>/…",
            ),
            ("rtsp://user:password", "rtsp://<invalid>/…"),
            (
                "rtsp://user:password@camera.test:bad/private?token=secret",
                "rtsp://<invalid>/…?<redacted>",
            ),
            (
                "https://user:password@camera.test/private",
                "<invalid media URL>",
            ),
        ] {
            let redacted = redact_url(url);
            assert_eq!(redacted, expected);
            assert!(!redacted.contains("password"));
            assert!(!redacted.contains("secret"));
            assert!(!redacted.contains("private"));
        }
    }

    #[test]
    fn diagnostic_redaction_handles_ipv6_and_leaves_plain_text_borrowed() {
        let redacted = redact_urls_in_text(
            "GET [RTSP://user:pass@[2001:db8::1]:554/private?token=one] failed; UDP://[ff02::1]:5004/?token=two refused",
        );
        let redacted = redacted.as_ref();
        assert_eq!(
            redacted,
            "GET [rtsp://[2001:db8::1]:554/…?<redacted> failed; udp://[ff02::1]:5004/…?<redacted> refused"
        );
        for secret in ["user", "pass", "private", "one", "two"] {
            assert!(!redacted.contains(secret));
        }
        assert!(matches!(
            redact_urls_in_text("plain ffmpeg diagnostic"),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn signed_url_redaction_consumes_punctuation_and_trailing_delimiters() {
        for punctuation in [')', ']', '"', '\'', '`'] {
            let url = format!(
                "RTSP://alice:{punctuation}password@camera.test:8554/private/live?token={punctuation}secret"
            );
            let expected = "rtsp://camera.test:8554/…?<redacted>";
            assert_eq!(redact_url(&url), expected);

            let parsed = NetUrl::parse(&url).unwrap();
            for shown in [parsed.redacted(), format!("{parsed:?}")] {
                assert!(!shown.contains("alice"), "{shown}");
                assert!(!shown.contains("password"), "{shown}");
                assert!(!shown.contains("private"), "{shown}");
                assert!(!shown.contains("secret"), "{shown}");
            }

            let invalid = format!(
                "rtsp://alice:{punctuation}password@camera.test:bad/private?token={punctuation}secret"
            );
            let error = NetUrl::parse(&invalid).unwrap_err().to_string();
            assert!(!error.contains("alice") && !error.contains("password"));
            assert!(!error.contains("private") && !error.contains("secret"));

            let diagnostic = format!("GET ({url}), failed");
            assert_eq!(
                redact_urls_in_text(&diagnostic),
                format!("GET ({expected} failed")
            );
        }

        for trailing in [")", "]", "\"", "'", "`", ",", ".", ";"] {
            let diagnostic = format!(
                "GET rtsp://alice:password@camera.test/private/live?token=secret{trailing} failed"
            );
            let redacted = redact_urls_in_text(&diagnostic);
            assert_eq!(
                redacted, "GET rtsp://camera.test/…?<redacted> failed",
                "{diagnostic}"
            );
            for secret in ["alice", "password", "private", "secret"] {
                assert!(!redacted.contains(secret), "{redacted}");
            }
        }
    }

    #[test]
    fn rejects_urls_above_the_size_limit() {
        let url = format!("rtsp://camera.test/{}", "a".repeat(MAX_URL_LEN));
        assert_eq!(
            NetUrl::parse(&url).unwrap_err().kind,
            NetUrlErrorKind::InvalidUrl
        );
    }
}

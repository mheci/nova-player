//! FTP/FTPS/SFTP/WebDAV URL handling. Pure string work: no sockets, no processes.
//!
//! `NetUrl` keeps the trimmed original URL for FFmpeg, but `Display` and `Debug`
//! only ever emit a redacted form, so both are safe to put in logs.

use std::borrow::Cow;
use std::fmt;
use std::net::Ipv6Addr;
use std::path::Path;

const MAX_URL_LEN: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetScheme {
    Ftp,
    Ftps,
    Sftp,
    Webdav,
    Webdavs,
}

impl NetScheme {
    fn from_scheme(text: &str) -> Option<Self> {
        if text.eq_ignore_ascii_case("ftp") {
            Some(Self::Ftp)
        } else if text.eq_ignore_ascii_case("ftps") {
            Some(Self::Ftps)
        } else if text.eq_ignore_ascii_case("sftp") {
            Some(Self::Sftp)
        } else if text.eq_ignore_ascii_case("webdav") {
            Some(Self::Webdav)
        } else if text.eq_ignore_ascii_case("webdavs") {
            Some(Self::Webdavs)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ftp => "ftp",
            Self::Ftps => "ftps",
            Self::Sftp => "sftp",
            Self::Webdav => "webdav",
            Self::Webdavs => "webdavs",
        }
    }

    /// FFmpeg has no `ftps` protocol; WebDAV is plain HTTP(S) as far as it is concerned.
    fn ffmpeg_scheme(self) -> Option<&'static str> {
        match self {
            Self::Ftp => Some("ftp"),
            Self::Ftps => None,
            Self::Sftp => Some("sftp"),
            Self::Webdav => Some("http"),
            Self::Webdavs => Some("https"),
        }
    }
}

/// A validated network URL. Credentials and query tokens stay in `raw` for FFmpeg only.
#[derive(Clone, PartialEq, Eq)]
pub struct NetUrl {
    scheme: NetScheme,
    raw: String,
    host: String,
    port: Option<u16>,
    userinfo: Option<String>,
    path: String,
    has_credentials: bool,
    has_suffix: bool,
}

impl NetUrl {
    /// Trim and validate one FTP/FTPS/SFTP/WebDAV URL. No I/O is performed.
    pub fn parse(input: &str) -> Result<Self, String> {
        let invalid = || {
            "invalid network URL: use one ftp://, ftps://, sftp://, webdav:// or webdavs:// URL without whitespace, backslashes or malformed percent escapes".to_owned()
        };
        let url = input.trim();
        if url.is_empty()
            || url.len() > MAX_URL_LEN
            || url
                .chars()
                .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\')
        {
            return Err(invalid());
        }
        let (scheme_text, rest) = url.split_once("://").ok_or_else(invalid)?;
        let scheme = NetScheme::from_scheme(scheme_text).ok_or_else(|| {
            format!(
                "unsupported network URL scheme {scheme_text:?}: use ftp, ftps, sftp, webdav or webdavs"
            )
        })?;

        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, suffix) = rest.split_at(authority_end);
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((userinfo, hostport)) => (Some(userinfo), hostport),
            None => (None, authority),
        };
        if let Some(info) = userinfo {
            if info.is_empty() || info.contains('@') || !valid_percent_encoding(info) {
                return Err(invalid());
            }
        }
        let (host, port) = parse_host_port(hostport).ok_or_else(invalid)?;

        let path_end = suffix.find(['?', '#']).unwrap_or(suffix.len());
        let path = &suffix[..path_end];
        if (!path.is_empty() && !path.starts_with('/')) || !valid_percent_encoding(suffix) {
            return Err(invalid());
        }

        Ok(Self {
            scheme,
            raw: url.to_owned(),
            host,
            port,
            userinfo: userinfo.map(str::to_owned),
            path: path.to_owned(),
            has_credentials: userinfo.is_some(),
            has_suffix: path_end != suffix.len(),
        })
    }

    pub fn scheme(&self) -> NetScheme {
        self.scheme
    }

    pub fn has_credentials(&self) -> bool {
        self.has_credentials
    }

    /// Validated host, including IPv6 brackets. Safe to log.
    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> Option<u16> {
        self.port
    }

    /// Raw, still percent-encoded userinfo. Callers must never log or echo this.
    pub fn userinfo(&self) -> Option<&str> {
        self.userinfo.as_deref()
    }

    /// Raw, still percent-encoded path; query and fragment are excluded.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The URL to hand to FFmpeg/native, with WebDAV aliases rewritten to HTTP(S).
    pub fn to_ffmpeg_url(&self) -> Result<String, String> {
        let scheme = self.scheme.ffmpeg_scheme().ok_or_else(|| {
            "FFmpeg has no ftps protocol; use sftp:// or https:// rather than downgrading to plain ftp".to_owned()
        })?;
        let (_, rest) = self
            .raw
            .split_once("://")
            .expect("parse checked the scheme");
        Ok(format!("{scheme}://{rest}"))
    }

    /// Host and port only; userinfo, path and query tokens are never shown.
    pub fn safe_display(&self) -> String {
        let mut display = format!("{}://{}", self.scheme.as_str(), self.host);
        if let Some(port) = self.port {
            display.push_str(&format!(":{port}"));
        }
        display.push_str("/…");
        if self.has_suffix {
            display.push_str("?<redacted>");
        }
        display
    }
}

impl fmt::Display for NetUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.safe_display())
    }
}

impl fmt::Debug for NetUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetUrl")
            .field("scheme", &self.scheme)
            .field("display", &self.safe_display())
            .field("has_credentials", &self.has_credentials)
            .finish()
    }
}

/// True when a source path looks like a supported network URL (cheap, no validation).
pub fn is_net_url(path: &Path) -> bool {
    path.to_str()
        .and_then(|text| text.trim().split_once("://"))
        .is_some_and(|(scheme, _)| NetScheme::from_scheme(scheme).is_some())
}

pub fn is_net_scheme(scheme: &str) -> bool {
    NetScheme::from_scheme(scheme).is_some()
}

/// Redact a URL for UI or logs; malformed URLs never echo their input either.
pub fn safe_display_url(url: &str) -> String {
    NetUrl::parse(url)
        .map(|parsed| parsed.safe_display())
        .unwrap_or_else(|_| "<invalid network URL>".to_owned())
}

/// Scrub network URLs from third-party diagnostics before they reach logs.
pub fn redact_net_urls_in_text(text: &str) -> Cow<'_, str> {
    if next_net_offset(text).is_none() {
        return Cow::Borrowed(text);
    }
    let mut cursor = 0;
    let mut output = String::with_capacity(text.len());
    while let Some(relative) = next_net_offset(&text[cursor..]) {
        let start = cursor + relative;
        output.push_str(&text[cursor..start]);
        let rest = &text[start..];
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        output.push_str(&safe_display_url(&rest[..end]));
        cursor = start + end;
    }
    output.push_str(&text[cursor..]);
    Cow::Owned(output)
}

fn next_net_offset(text: &str) -> Option<usize> {
    ["ftp://", "ftps://", "sftp://", "webdav://", "webdavs://"]
        .iter()
        .filter_map(|scheme| {
            text.as_bytes()
                .windows(scheme.len())
                .position(|window| window.eq_ignore_ascii_case(scheme.as_bytes()))
        })
        .min()
}

pub(crate) fn parse_host_port(authority: &str) -> Option<(String, Option<u16>)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        if host.parse::<Ipv6Addr>().is_err() {
            return None;
        }
        let tail = &rest[end + 1..];
        let port = if tail.is_empty() {
            None
        } else {
            Some(valid_port(tail.strip_prefix(':')?)?)
        };
        return Some((format!("[{host}]"), port));
    }
    if authority.matches(':').count() > 1 {
        return None;
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(valid_port(port)?)),
        None => (authority, None),
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.is_empty() || host.len() > 253 || !host.split('.').all(valid_label) {
        return None;
    }
    Some((host.to_owned(), port))
}

pub(crate) fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn valid_port(text: &str) -> Option<u16> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<u16>().ok().filter(|port| *port != 0)
}

pub(crate) fn valid_percent_encoding(text: &str) -> bool {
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

#[cfg(test)]
mod tests {
    use super::{
        is_net_scheme, is_net_url, redact_net_urls_in_text, safe_display_url, NetScheme, NetUrl,
    };
    use std::borrow::Cow;
    use std::path::Path;

    #[test]
    fn schemes_are_classified_and_rewritten_for_ffmpeg() {
        let cases = [
            ("ftp://host/a.mp4", NetScheme::Ftp, "ftp://host/a.mp4"),
            ("sftp://host/a.mp4", NetScheme::Sftp, "sftp://host/a.mp4"),
            (
                "WEBDAV://host/a.mp4",
                NetScheme::Webdav,
                "http://host/a.mp4",
            ),
            (
                "webdavs://host/a.mp4",
                NetScheme::Webdavs,
                "https://host/a.mp4",
            ),
        ];
        for (input, scheme, ffmpeg) in cases {
            let url = NetUrl::parse(input).unwrap();
            assert_eq!(url.scheme(), scheme);
            assert_eq!(url.to_ffmpeg_url().unwrap(), ffmpeg);
        }
        assert!(is_net_scheme("FTPS"));
        assert!(!is_net_scheme("file"));
    }

    #[test]
    fn ftps_is_rejected_for_ffmpeg_instead_of_downgraded() {
        let url = NetUrl::parse("ftps://user:pass@host:990/secret.mp4").unwrap();
        assert_eq!(url.scheme(), NetScheme::Ftps);
        let error = url.to_ffmpeg_url().unwrap_err();
        assert!(error.contains("no ftps protocol"));
        assert!(!error.contains("pass"));
    }

    #[test]
    fn valid_urls_are_accepted() {
        for url in [
            "ftp://media.example/a.mp4",
            "ftp://user:pass@media.example:2121/dir/a.mp4",
            "sftp://user@media.example:22/home/a.mkv",
            "webdav://media.example/share/a.mp4",
            "webdavs://user:pass@[::1]:443/a.mp4?token=x",
            "FTP://MEDIA.EXAMPLE./A.MP4",
            "ftp://[fe80::1]/a.mp4",
            "ftp://host",
        ] {
            assert!(NetUrl::parse(url).is_ok(), "should accept {url:?}");
        }
    }

    #[test]
    fn invalid_urls_are_rejected() {
        for url in [
            "",
            "   ",
            "a.mp4",
            r"C:\media\a.mp4",
            r"ftp://host\@evil/a.mp4",
            "file:///C:/a.mp4",
            "http://host/a.mp4",
            "ftp://",
            "ftp:///a.mp4",
            "ftp://host/a b.mp4",
            "ftp://host/a\nmp4",
            "ftp://exa mple.com/a.mp4",
            "ftp://-host.example/a.mp4",
            "ftp://host..example/a.mp4",
            "ftp://host:/a.mp4",
            "ftp://host:0/a.mp4",
            "ftp://host:65536/a.mp4",
            "ftp://host:abc/a.mp4",
            "ftp://user:pass@host@evil/a.mp4",
            "ftp://@host/a.mp4",
            "ftp://[gg::1]/a.mp4",
            "ftp://[::1]bad/a.mp4",
            "ftp://[::1/a.mp4",
            "ftp://host/a%zz.mp4",
        ] {
            assert!(NetUrl::parse(url).is_err(), "should reject {url:?}");
        }
        assert!(NetUrl::parse(&format!("ftp://host/{}", "a".repeat(17 * 1024))).is_err());
    }

    #[test]
    fn credentials_and_query_are_redacted_everywhere() {
        let url =
            NetUrl::parse("ftp://alice:s3cr3t@media.example:2121/a.mp4?token=abc123").unwrap();
        assert!(url.has_credentials());
        let display = url.safe_display();
        assert_eq!(display, "ftp://media.example:2121/…?<redacted>");
        assert_eq!(display, url.to_string());
        let debug = format!("{url:?}");
        assert!(!debug.contains("alice") && !debug.contains("s3cr3t"));
        assert!(!debug.contains("abc123"));
        assert_eq!(
            safe_display_url("WEBDAVS://bob:pw@host:443/x?k=v"),
            "webdavs://host:443/…?<redacted>"
        );
        assert!(safe_display_url("ftp://%zz@host/x").contains("invalid network URL"));
    }

    #[test]
    fn percent_encoding_is_validated_and_preserved_for_ffmpeg() {
        let url = NetUrl::parse("ftp://user%40corp:p%40ss%2Fword@host:21/a%20b%2Fc.mp4").unwrap();
        assert!(url.has_credentials());
        assert_eq!(
            url.to_ffmpeg_url().unwrap(),
            "ftp://user%40corp:p%40ss%2Fword@host:21/a%20b%2Fc.mp4"
        );
        assert!(!url.safe_display().contains("corp"));
        for bad in [
            "ftp://user:p%ss@host/a.mp4",
            "ftp://user:p%4@host/a.mp4",
            "ftp://user:p%@host/a.mp4",
            "ftp://host/a%2.mp4",
            "ftp://host/a.mp4?x=%",
        ] {
            assert!(NetUrl::parse(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn ipv6_authorities_are_validated_and_displayed() {
        let url = NetUrl::parse("sftp://[2001:db8::1]:2222/media/a.mp4").unwrap();
        assert_eq!(url.safe_display(), "sftp://[2001:db8::1]:2222/…");
        assert_eq!(
            url.to_ffmpeg_url().unwrap(),
            "sftp://[2001:db8::1]:2222/media/a.mp4"
        );
        for bad in [
            "ftp://[::1]:x/a.mp4",
            "ftp://[::1]:0/a.mp4",
            "ftp://[::1]:70000/a.mp4",
            "ftp://[::1]]/a.mp4",
        ] {
            assert!(NetUrl::parse(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn predicates_ignore_local_paths_and_unsupported_schemes() {
        for url in [
            "ftp://host/a.mp4",
            " FTPS://host/a.mp4 ",
            "sftp://host/a.mp4",
            "webdav://host/a.mp4",
            "webdavs://host/a.mp4",
        ] {
            assert!(is_net_url(Path::new(url)), "should detect {url:?}");
        }
        for path in [
            r"C:\media\a.mp4",
            "media/a.mp4",
            "http://host/a.mp4",
            "file://host/a.mp4",
            "ftp:host/a.mp4",
        ] {
            assert!(!is_net_url(Path::new(path)), "should ignore {path:?}");
        }
    }

    #[test]
    fn diagnostics_are_redacted_without_touching_plain_text() {
        let plain = "plain ffmpeg diagnostic";
        assert!(matches!(redact_net_urls_in_text(plain), Cow::Borrowed(_)));
        let diagnostic = redact_net_urls_in_text(
            "GET \"sftp://alice:pw@host:22/a.mp4?sig=secret\" failed: FTP://bob:pw@other/x",
        );
        assert!(!diagnostic.contains("alice") && !diagnostic.contains("pw"));
        assert!(!diagnostic.contains("secret") && !diagnostic.contains("bob"));
        assert!(diagnostic.contains("sftp://host:22/…?<redacted>"));
        assert!(diagnostic.contains("ftp://other/…"));
    }

    #[test]
    fn diagnostics_redact_through_punctuation_inside_urls() {
        for punctuation in [')', ']', '"', '\'', '`', '}'] {
            let input = format!(
                "GET ftp://alice:{punctuation}password@host/media.mp4?token={punctuation}secret failed"
            );
            let redacted = redact_net_urls_in_text(&input);
            assert!(!redacted.contains("alice"), "{redacted}");
            assert!(!redacted.contains("password"), "{redacted}");
            assert!(!redacted.contains("secret"), "{redacted}");
            assert!(redacted.contains("ftp://host/…?<redacted>"), "{redacted}");
        }
    }
}

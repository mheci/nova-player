//! Validated media and proxy URLs.
//!
//! The exact bytes yt-dlp returned are kept for playback, but `Debug` never
//! prints them. `as_str()` is the only way to get the full value and callers
//! must not log it.

use std::fmt;

use url::Url;

use crate::error::YtdlpError;

/// Hard cap for a page or media URL. yt-dlp URLs can be long but not unbounded.
pub const MAX_URL_LEN: usize = 16 * 1024;
/// Hard cap for a proxy URL.
pub const MAX_PROXY_URL_LEN: usize = 4 * 1024;

/// A validated `http`/`https` media URL.
#[derive(Clone, PartialEq, Eq)]
pub struct StreamUrl(String);

impl StreamUrl {
    /// Validate and keep a direct media URL.
    pub fn parse(raw: &str) -> Result<Self, YtdlpError> {
        let url = validate_http_url(raw, MAX_URL_LEN)?;
        Ok(Self(url))
    }

    /// The exact URL. Do not log this value.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn scheme(&self) -> &'static str {
        if self
            .0
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https"))
        {
            "https"
        } else {
            "http"
        }
    }
}

impl fmt::Debug for StreamUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("StreamUrl")
            .field(&crate::redact::redact_url(&self.0))
            .finish()
    }
}

/// A validated proxy URL. It may contain userinfo; `Debug` strips it.
#[derive(Clone, PartialEq, Eq)]
pub struct ProxyUrl(String);

impl ProxyUrl {
    /// Validate an HTTP(S) or SOCKS proxy URL.
    pub fn parse(raw: &str) -> Result<Self, YtdlpError> {
        let raw = raw.trim();
        if raw.is_empty()
            || raw.len() > MAX_PROXY_URL_LEN
            || raw.chars().any(|ch| ch.is_control() || ch.is_whitespace())
        {
            return Err(YtdlpError::InvalidOptions("invalid proxy URL"));
        }
        let parsed =
            Url::parse(raw).map_err(|_| YtdlpError::InvalidOptions("invalid proxy URL"))?;
        if !matches!(
            parsed.scheme(),
            "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
        ) || parsed.host_str().is_none()
        {
            return Err(YtdlpError::InvalidOptions("invalid proxy URL"));
        }
        Ok(Self(raw.to_owned()))
    }

    /// The exact proxy URL, including any credentials. Do not log it.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ProxyUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ProxyUrl")
            .field(&crate::redact::redact_url(&self.0))
            .finish()
    }
}

/// Validate a user-entered page URL and return its trimmed form.
pub fn normalize_input_url(raw: &str) -> Result<String, YtdlpError> {
    validate_http_url(raw, MAX_URL_LEN)
}

pub(crate) fn validate_http_url(raw: &str, max_len: usize) -> Result<String, YtdlpError> {
    let raw = raw.trim();
    if raw.is_empty()
        || raw.len() > max_len
        || raw.chars().any(|ch| ch.is_control() || ch.is_whitespace())
        || raw.contains('\\')
    {
        return Err(YtdlpError::UnsupportedUrl);
    }
    let parsed = Url::parse(raw).map_err(|_| YtdlpError::UnsupportedUrl)?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(YtdlpError::UnsupportedUrl);
    }
    Ok(raw.to_owned())
}

#[cfg(test)]
mod tests {
    use super::{normalize_input_url, ProxyUrl, StreamUrl};

    #[test]
    fn accepts_http_urls_with_query_and_unicode_path() {
        assert_eq!(
            normalize_input_url("  https://example.test/video?x=1&y=2#part ").unwrap(),
            "https://example.test/video?x=1&y=2#part"
        );
        assert!(normalize_input_url("https://example.test/ünicode").is_ok());
        assert!(normalize_input_url("http://[::1]:8080/v").is_ok());
    }

    #[test]
    fn rejects_other_schemes_userinfo_and_control_characters() {
        for url in [
            "file:///C:/secret.mkv",
            "magnet:?xt=urn:btih:secret",
            "https://user:pass@example.test/v",
            "https://example.test/a b",
            "https://example.test/a\nb",
            "https://example.test\\@evil.test/v",
            "https://",
            "",
        ] {
            assert!(normalize_input_url(url).is_err(), "{url:?} was accepted");
        }
        assert!(normalize_input_url(&format!("https://e.test/{}", "a".repeat(17_000))).is_err());
    }

    #[test]
    fn debug_redacts_media_urls() {
        let url = StreamUrl::parse("https://cdn.example.test/private?token=SECRET").unwrap();
        let debug = format!("{url:?}");
        assert!(!debug.contains("SECRET"));
        assert!(!debug.contains("private"));
        assert!(debug.contains("cdn.example.test"));
        assert_eq!(
            url.as_str(),
            "https://cdn.example.test/private?token=SECRET"
        );
    }

    #[test]
    fn proxy_validation_allows_credentials_but_debug_hides_them() {
        let proxy = ProxyUrl::parse("socks5://user:pass@127.0.0.1:1080").unwrap();
        let debug = format!("{proxy:?}");
        assert!(!debug.contains("pass"));
        assert!(!debug.contains("user"));
        assert!(debug.contains("127.0.0.1:1080"));
        assert!(ProxyUrl::parse("ftp://127.0.0.1:21").is_err());
        assert!(ProxyUrl::parse("not a url").is_err());
    }
}

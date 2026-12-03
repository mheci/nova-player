//! Validated HTTP headers returned by yt-dlp.
//!
//! Values are available through [`Headers::iter`] for the HTTP client, but
//! `Debug` prints names only. Cookies, authorization tokens and signed query
//! headers therefore cannot leak through a log statement by accident.

use std::fmt;

use crate::error::YtdlpError;

/// Maximum number of headers from one metadata object after merging.
pub const MAX_HEADERS: usize = 32;
/// Maximum header-name length.
pub const MAX_HEADER_NAME_LEN: usize = 128;
/// Maximum header-value length.
pub const MAX_HEADER_VALUE_LEN: usize = 4096;
/// Maximum total name + value bytes after merging.
pub const MAX_HEADER_BYTES: usize = 64 * 1024;

/// An ordered, case-insensitively deduplicated set of HTTP headers.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct Headers(Vec<(String, String)>);

impl Headers {
    /// Validate and deduplicate headers. Later values win.
    pub fn from_pairs<I, K, V>(pairs: I) -> Result<Self, YtdlpError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut headers: Vec<(String, String)> = Vec::new();
        for (name, value) in pairs {
            let name = name.into();
            let value = value.into();
            validate_header(&name, &value)?;
            if let Some(existing) = headers
                .iter_mut()
                .find(|(existing, _)| existing.eq_ignore_ascii_case(&name))
            {
                *existing = (name, value);
            } else {
                headers.push((name, value));
            }
        }
        validate_set(&headers)?;
        Ok(Self(headers))
    }

    /// Iterate over validated `(name, value)` pairs.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    /// Case-insensitive lookup.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn merged(&self, overrides: &Self) -> Result<Self, YtdlpError> {
        let mut pairs: Vec<(String, String)> = self.0.clone();
        for (name, value) in &overrides.0 {
            if let Some(existing) = pairs
                .iter_mut()
                .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
            {
                *existing = (name.clone(), value.clone());
            } else {
                pairs.push((name.clone(), value.clone()));
            }
        }
        validate_set(&pairs)?;
        Ok(Self(pairs))
    }
}

impl fmt::Debug for Headers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.0.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_tuple("Headers").field(&names).finish()
    }
}

fn validate_header(name: &str, value: &str) -> Result<(), YtdlpError> {
    if name.is_empty()
        || name.len() > MAX_HEADER_NAME_LEN
        || !name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
        || value.len() > MAX_HEADER_VALUE_LEN
        || value.chars().any(char::is_control)
    {
        return Err(YtdlpError::InvalidOptions("invalid HTTP header"));
    }
    Ok(())
}

fn validate_set(headers: &[(String, String)]) -> Result<(), YtdlpError> {
    if headers.len() > MAX_HEADERS {
        return Err(YtdlpError::InvalidOptions("too many HTTP headers"));
    }
    let mut total = 0usize;
    for (name, value) in headers {
        if name.is_empty()
            || name.len() > MAX_HEADER_NAME_LEN
            || value.len() > MAX_HEADER_VALUE_LEN
            || value.chars().any(char::is_control)
        {
            return Err(YtdlpError::InvalidOptions("invalid HTTP header"));
        }
        total = total
            .saturating_add(name.len())
            .saturating_add(value.len())
            .saturating_add(4);
        if total > MAX_HEADER_BYTES {
            return Err(YtdlpError::InvalidOptions(
                "HTTP headers exceed the size limit",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Headers;

    #[test]
    fn deduplicates_case_insensitively_and_keeps_last_value() {
        let headers = Headers::from_pairs([
            ("User-Agent", "first"),
            ("user-agent", "second"),
            ("Referer", "https://example.test/"),
        ])
        .unwrap();
        assert_eq!(headers.len(), 2);
        assert_eq!(headers.get("USER-AGENT"), Some("second"));
    }

    #[test]
    fn rejects_injection_and_oversized_values() {
        assert!(Headers::from_pairs([("X-Test", "ok\r\nInjected: yes")]).is_err());
        assert!(Headers::from_pairs([("Bad Name", "value")]).is_err());
        assert!(Headers::from_pairs([("X-Test", "value"), ("X-Test-2", "v")]).is_ok());
        assert!(Headers::from_pairs([("X-Test", "v".repeat(4097))]).is_err());
        let mut pairs = Vec::new();
        for index in 0..33 {
            pairs.push((format!("X-Test-{index}"), "value"));
        }
        assert!(Headers::from_pairs(pairs).is_err());
    }

    #[test]
    fn debug_prints_names_but_never_values() {
        let headers = Headers::from_pairs([
            ("User-Agent", "AgentValue"),
            ("Cookie", "session=SECRET"),
            ("Authorization", "Bearer TOKEN"),
        ])
        .unwrap();
        let debug = format!("{headers:?}");
        assert!(debug.contains("Cookie"));
        assert!(!debug.contains("SECRET"));
        assert!(!debug.contains("TOKEN"));
        assert!(!debug.contains("AgentValue"));
    }
}

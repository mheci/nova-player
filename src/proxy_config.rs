//! UI-free proxy configuration model. Pure parsing and mapping only: no sockets,
//! no processes, no GPUI and no credential-store access.
//!
//! Settings hold proxy URLs and an optional credential-store *key reference*;
//! never a password field. URL userinfo is kept intact for subprocesses, but
//! every `Debug`, `Display`, display-mapping and error surface is redacted.

use std::fmt;
use std::net::IpAddr;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::credentials::TARGET_PREFIX;
use crate::net_webdav::{parse_host_port, valid_label, valid_percent_encoding};
use crate::provider_config::{KeyPresence, KeyPresenceSource};

const MAX_URL_LEN: usize = 1024;
const MAX_KEY_LEN: usize = 64;
const MAX_BYPASS_ENTRIES: usize = 64;

/// Loopback is always direct, whatever the user puts in the bypass list.
const LOOPBACK: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ProxyMode {
    #[default]
    Off,
    System,
    Manual,
}

impl ProxyMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::System => "system",
            Self::Manual => "manual",
        }
    }
}

impl fmt::Display for ProxyMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProxyFamily {
    Http,
    Socks,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyScheme {
    Http,
    Https,
    Socks5,
    Socks5h,
}

impl ProxyScheme {
    fn parse(text: &str) -> Option<Self> {
        if text.eq_ignore_ascii_case("http") {
            Some(Self::Http)
        } else if text.eq_ignore_ascii_case("https") {
            Some(Self::Https)
        } else if text.eq_ignore_ascii_case("socks5") {
            Some(Self::Socks5)
        } else if text.eq_ignore_ascii_case("socks5h") {
            Some(Self::Socks5h)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Socks5 => "socks5",
            Self::Socks5h => "socks5h",
        }
    }

    fn family(self) -> ProxyFamily {
        match self {
            Self::Http | Self::Https => ProxyFamily::Http,
            Self::Socks5 | Self::Socks5h => ProxyFamily::Socks,
        }
    }

    fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
            Self::Socks5 | Self::Socks5h => 1080,
        }
    }
}

/// Validation failures never echo the rejected input, so an invalid URL with a
/// password cannot leak through an error message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyUrlError {
    InvalidUrl,
    UnsupportedScheme,
    InvalidUserinfo,
}

impl fmt::Display for ProxyUrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidUrl => {
                "invalid proxy URL: expected scheme://host[:port] without whitespace, backslashes, paths or malformed escapes"
            }
            Self::UnsupportedScheme => {
                "unsupported proxy scheme: use http, https, socks5 or socks5h"
            }
            Self::InvalidUserinfo => "invalid proxy userinfo: percent-encode reserved characters",
        })
    }
}

impl std::error::Error for ProxyUrlError {}

/// A validated proxy endpoint. `to_url` carries the full URL (including
/// userinfo) for subprocesses; `Debug`/`Display` never do.
#[derive(Clone, PartialEq, Eq)]
pub struct ProxyUrl {
    scheme: ProxyScheme,
    host: String,
    port: u16,
    userinfo: Option<String>,
}

impl ProxyUrl {
    pub fn parse(input: &str) -> Result<Self, ProxyUrlError> {
        let url = input.trim();
        if url.is_empty()
            || url.len() > MAX_URL_LEN
            || url
                .chars()
                .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\')
        {
            return Err(ProxyUrlError::InvalidUrl);
        }
        let (scheme_text, rest) = url.split_once("://").ok_or(ProxyUrlError::InvalidUrl)?;
        let scheme = ProxyScheme::parse(scheme_text).ok_or(ProxyUrlError::UnsupportedScheme)?;
        // A proxy URL is an authority, not a resource: no path, query or fragment.
        if rest.contains(['/', '?', '#']) {
            return Err(ProxyUrlError::InvalidUrl);
        }
        let (userinfo, hostport) = match rest.rsplit_once('@') {
            Some((info, hostport)) => (Some(info), hostport),
            None => (None, rest),
        };
        if let Some(info) = userinfo {
            let has_user = info
                .split_once(':')
                .map(|(user, _)| !user.is_empty())
                .unwrap_or(true);
            if info.is_empty()
                || !has_user
                || info.contains('@')
                || !valid_percent_encoding(info)
                || !safe_userinfo(info)
            {
                return Err(ProxyUrlError::InvalidUserinfo);
            }
        }
        let (host, port) = parse_host_port(hostport).ok_or(ProxyUrlError::InvalidUrl)?;
        Ok(Self {
            scheme,
            host,
            port: port.unwrap_or_else(|| scheme.default_port()),
            userinfo: userinfo.map(str::to_owned),
        })
    }

    pub fn scheme(&self) -> ProxyScheme {
        self.scheme
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn has_credentials(&self) -> bool {
        self.userinfo.is_some()
    }

    fn family(&self) -> ProxyFamily {
        self.scheme.family()
    }

    /// Full URL for an argv entry or environment value. Callers must not log it.
    pub fn to_url(&self) -> String {
        let auth = self
            .userinfo
            .as_deref()
            .map(|info| format!("{info}@"))
            .unwrap_or_default();
        format!(
            "{}://{auth}{}:{}",
            self.scheme.as_str(),
            self.host,
            self.port
        )
    }

    /// Scheme, host and port only; userinfo is replaced with a fixed marker.
    pub fn safe_display(&self) -> String {
        let auth = if self.has_credentials() {
            "<credentials>@"
        } else {
            ""
        };
        format!(
            "{}://{auth}{}:{}",
            self.scheme.as_str(),
            self.host,
            self.port
        )
    }
}

impl fmt::Display for ProxyUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.safe_display())
    }
}

impl fmt::Debug for ProxyUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyUrl")
            .field("scheme", &self.scheme)
            .field("display", &self.safe_display())
            .field("has_credentials", &self.has_credentials())
            .finish()
    }
}

/// Redact an arbitrary saved URL for UI or logs. Invalid input is never echoed.
pub fn safe_url_display(raw: &str) -> String {
    ProxyUrl::parse(raw)
        .map(|url| url.safe_display())
        .unwrap_or_else(|_| "<invalid proxy URL>".to_owned())
}

fn safe_userinfo(info: &str) -> bool {
    // argv is passed without a shell; reject raw shell metacharacters anyway so
    // a password must be percent-encoded before it reaches any other consumer.
    !info.bytes().any(|byte| {
        matches!(
            byte,
            b'"' | b'\'' | b'`' | b'$' | b'&' | b'|' | b';' | b'<' | b'>' | b'(' | b')'
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyConfigError {
    InvalidUrl(&'static str),
    UnsupportedScheme(&'static str),
    InvalidUserinfo(&'static str),
    WrongScheme(&'static str),
    MissingManualProxy,
    InvalidCredentialKey,
    InvalidBypassEntry,
    TooManyBypassEntries,
}

impl fmt::Display for ProxyConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(field) => write!(f, "invalid {field} proxy URL"),
            Self::UnsupportedScheme(field) => {
                write!(f, "unsupported scheme for the {field} proxy")
            }
            Self::InvalidUserinfo(field) => write!(f, "invalid {field} proxy userinfo"),
            Self::WrongScheme(field) => {
                write!(f, "{field} proxy needs an http/https or socks5/socks5h URL")
            }
            Self::MissingManualProxy => f.write_str("manual mode needs at least one proxy URL"),
            Self::InvalidCredentialKey => f.write_str("invalid proxy credential key"),
            Self::InvalidBypassEntry => f.write_str("invalid proxy bypass entry"),
            Self::TooManyBypassEntries => write!(f, "at most {MAX_BYPASS_ENTRIES} bypass entries"),
        }
    }
}

impl std::error::Error for ProxyConfigError {}

/// Persisted proxy settings. The credential field is a Credential Manager key
/// suffix only; no password is ever stored here.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProxyConfig {
    pub mode: ProxyMode,
    /// HTTP proxy URL (`http`/`https` scheme).
    pub http: Option<String>,
    /// HTTPS proxy URL (`http`/`https` scheme).
    pub https: Option<String>,
    /// SOCKS proxy URL (`socks5`/`socks5h` scheme).
    pub socks5: Option<String>,
    /// Hosts, domains and suffixes that bypass the proxy.
    pub bypass: Vec<String>,
    /// Credential-store key suffix for the proxy password, if one is needed.
    pub credential_key: Option<String>,
}

impl fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyConfig")
            .field("mode", &self.mode)
            .field("http", &display_option(self.http.as_deref()))
            .field("https", &display_option(self.https.as_deref()))
            .field("socks5", &display_option(self.socks5.as_deref()))
            .field("bypass", &self.bypass)
            .field("has_credential_key", &self.credential_key.is_some())
            .finish()
    }
}

impl ProxyConfig {
    /// Shape-check every stored field before it is used to launch a process.
    pub fn validate(&self) -> Result<(), ProxyConfigError> {
        let mut found = false;
        for (field, raw, family) in [
            ("http", self.http.as_deref(), ProxyFamily::Http),
            ("https", self.https.as_deref(), ProxyFamily::Http),
            ("socks5", self.socks5.as_deref(), ProxyFamily::Socks),
        ] {
            let Some(raw) = raw.filter(|value| !value.trim().is_empty()) else {
                continue;
            };
            let url = ProxyUrl::parse(raw).map_err(|error| field_error(field, error))?;
            if url.family() != family {
                return Err(ProxyConfigError::WrongScheme(field));
            }
            found = true;
        }
        if self.mode == ProxyMode::Manual && !found {
            return Err(ProxyConfigError::MissingManualProxy);
        }
        if let Some(key) = &self.credential_key {
            validate_credential_key(key)?;
        }
        if self.bypass.len() > MAX_BYPASS_ENTRIES {
            return Err(ProxyConfigError::TooManyBypassEntries);
        }
        for entry in &self.bypass {
            normalize_bypass(entry).ok_or(ProxyConfigError::InvalidBypassEntry)?;
        }
        Ok(())
    }

    /// One-line, log-safe summary of the configuration.
    pub fn safe_display(&self) -> String {
        format!(
            "proxy(mode={}, http={}, https={}, socks5={}, bypass={}, credentials={})",
            self.mode,
            display_option(self.http.as_deref()),
            display_option(self.https.as_deref()),
            display_option(self.socks5.as_deref()),
            self.bypass.len(),
            if self.credential_key.is_some() {
                "referenced"
            } else {
                "none"
            }
        )
    }

    /// Full Windows Credential Manager target name, e.g. `nova-player/proxy-main`.
    pub fn credential_target_name(&self) -> Option<String> {
        self.credential_key
            .as_deref()
            .map(|key| format!("{TARGET_PREFIX}proxy-{key}"))
    }

    /// Presence-only view: the secret never enters this module.
    pub fn credential_presence(&self, source: &dyn KeyPresenceSource) -> KeyPresence {
        match self.credential_target_name() {
            Some(target) => source.presence(&target),
            None => KeyPresence::Missing,
        }
    }

    /// Process-facing proxy settings. Values include userinfo: never log the
    /// returned struct directly; use `ProxyLaunch::redacted` or its `Debug`.
    pub fn launch(&self) -> ProxyLaunch {
        let mut launch = ProxyLaunch::default();
        match self.mode {
            ProxyMode::Off => launch.env.push(("NO_PROXY", "*".to_owned())),
            ProxyMode::System => launch.env.push(("NO_PROXY", self.no_proxy_value())),
            ProxyMode::Manual => {
                let http = parsed(self.http.as_deref(), ProxyFamily::Http);
                let https = parsed(self.https.as_deref(), ProxyFamily::Http);
                let socks = parsed(self.socks5.as_deref(), ProxyFamily::Socks);
                let primary = http
                    .clone()
                    .or_else(|| https.clone())
                    .or_else(|| socks.clone());

                // mpv has only `--http-proxy` (curl handles SOCKS URLs there too).
                if let Some(url) = &primary {
                    launch.mpv.push(("http-proxy".to_owned(), url.to_url()));
                    launch.ytdlp_proxy = Some(url.to_url());
                }
                if let Some(url) = http.as_ref().or(primary.as_ref()) {
                    launch.env.push(("HTTP_PROXY", url.to_url()));
                }
                if let Some(url) = https.as_ref().or(primary.as_ref()) {
                    launch.env.push(("HTTPS_PROXY", url.to_url()));
                }
                if let Some(url) = socks.as_ref().or(primary.as_ref()) {
                    launch.env.push(("ALL_PROXY", url.to_url()));
                }
                launch.env.push(("NO_PROXY", self.no_proxy_value()));
            }
        }
        launch
    }

    /// Comma-separated `NO_PROXY` value: loopback first, then bypass entries.
    pub fn no_proxy_value(&self) -> String {
        let mut values: Vec<String> = LOOPBACK.iter().map(|host| (*host).to_owned()).collect();
        for entry in &self.bypass {
            if let Some(host) = normalize_bypass(entry) {
                if !values.contains(&host) {
                    values.push(host);
                }
            }
        }
        values.join(",")
    }
}

fn field_error(field: &'static str, error: ProxyUrlError) -> ProxyConfigError {
    match error {
        ProxyUrlError::InvalidUrl => ProxyConfigError::InvalidUrl(field),
        ProxyUrlError::UnsupportedScheme => ProxyConfigError::UnsupportedScheme(field),
        ProxyUrlError::InvalidUserinfo => ProxyConfigError::InvalidUserinfo(field),
    }
}

fn parsed(raw: Option<&str>, family: ProxyFamily) -> Option<ProxyUrl> {
    raw.and_then(|value| ProxyUrl::parse(value).ok())
        .filter(|url| url.family() == family)
}

fn display_option(raw: Option<&str>) -> String {
    raw.map(safe_url_display)
        .unwrap_or_else(|| "none".to_owned())
}

fn validate_credential_key(key: &str) -> Result<(), ProxyConfigError> {
    if key.is_empty()
        || key.len() > MAX_KEY_LEN
        || key
            .bytes()
            .any(|byte| !(byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')))
    {
        return Err(ProxyConfigError::InvalidCredentialKey);
    }
    Ok(())
}

/// Normalize one bypass entry to a lowercase host, domain or suffix. A leading
/// `.` or `*.` means "this domain and its subdomains".
fn normalize_bypass(entry: &str) -> Option<String> {
    let trimmed = entry.trim();
    if trimmed.is_empty()
        || trimmed.len() > 253
        || trimmed
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return None;
    }
    let host = trimmed
        .strip_prefix("*.")
        .or_else(|| trimmed.strip_prefix('.'))
        .unwrap_or(trimmed);
    if host.is_empty() || host.len() > 253 {
        return None;
    }
    if host.parse::<IpAddr>().is_ok() {
        return Some(host.to_ascii_lowercase());
    }
    if !host.split('.').all(valid_label) {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

/// Hosts that must always be direct: loopback IPs, `localhost` and subdomains.
pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim();
    let bare = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host)
        .trim_end_matches('.');
    bare.eq_ignore_ascii_case("localhost")
        || bare.ends_with(".localhost")
        || IpAddr::from_str(bare).is_ok_and(|ip| ip.is_loopback())
}

/// True when a host should bypass the proxy. Loopback is unconditional.
pub fn bypass_matches(host: &str, bypass: &[String]) -> bool {
    if is_loopback_host(host) {
        return true;
    }
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    bypass
        .iter()
        .filter_map(|entry| normalize_bypass(entry))
        .any(|entry| {
            if entry.parse::<IpAddr>().is_ok() {
                host == entry
            } else {
                host == entry
                    || host
                        .strip_suffix(&entry)
                        .is_some_and(|rest| rest.ends_with('.'))
            }
        })
}

/// Process-facing mapping. Full values are kept here for argv/env; `Debug` is
/// redacted so logging the mapping cannot disclose proxy credentials.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ProxyLaunch {
    /// `("--http-proxy", "<url>")` pairs, formatted as `--name=value` by the caller.
    pub mpv: Vec<(String, String)>,
    /// Environment pairs to apply to engine/probe subprocesses.
    pub env: Vec<(&'static str, String)>,
    /// URL to pass after yt-dlp's `--proxy` flag.
    pub ytdlp_proxy: Option<String>,
}

impl ProxyLaunch {
    pub fn ytdlp_args(&self) -> Vec<String> {
        match &self.ytdlp_proxy {
            Some(url) => vec!["--proxy".to_owned(), url.clone()],
            None => Vec::new(),
        }
    }

    pub fn redacted(&self) -> Self {
        Self {
            mpv: self
                .mpv
                .iter()
                .map(|(name, value)| (name.clone(), safe_url_display(value)))
                .collect(),
            env: self
                .env
                .iter()
                .map(|(name, value)| (*name, safe_url_display(value)))
                .collect(),
            ytdlp_proxy: self.ytdlp_proxy.as_deref().map(safe_url_display),
        }
    }
}

impl fmt::Debug for ProxyLaunch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted = self.redacted();
        f.debug_struct("ProxyLaunch")
            .field("mpv", &redacted.mpv)
            .field("env", &redacted.env)
            .field("ytdlp_args", &redacted.ytdlp_args())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    const SECRET: &str = "S3cr3t-proxy-password";
    const HTTP: &str = "http://alice:S3cr3t-proxy-password@proxy.example:8080";
    const HTTPS: &str = "https://proxy.example:8443";
    const SOCKS: &str = "socks5h://proxy.example:1080";

    fn manual() -> ProxyConfig {
        ProxyConfig {
            mode: ProxyMode::Manual,
            http: Some(HTTP.into()),
            https: Some(HTTPS.into()),
            socks5: Some(SOCKS.into()),
            bypass: vec![".example.com".into(), "192.168.1.10".into()],
            credential_key: None,
        }
    }

    #[derive(Default)]
    struct FakePresence {
        keys: BTreeMap<String, String>,
    }

    impl KeyPresenceSource for FakePresence {
        fn presence(&self, target: &str) -> KeyPresence {
            match self.keys.get(target) {
                None => KeyPresence::Missing,
                Some(secret) if secret.is_empty() => KeyPresence::InvalidFormat,
                Some(_) => KeyPresence::Configured,
            }
        }
    }

    #[test]
    fn proxy_urls_parse_schemes_hosts_ports_and_userinfo() {
        let url = ProxyUrl::parse(HTTP).unwrap();
        assert_eq!(url.scheme(), ProxyScheme::Http);
        assert_eq!(url.host(), "proxy.example");
        assert_eq!(url.port(), 8080);
        assert!(url.has_credentials());
        assert_eq!(url.to_url(), HTTP);

        let url = ProxyUrl::parse("HTTPS://[2001:db8::1]:3128").unwrap();
        assert_eq!(url.scheme(), ProxyScheme::Https);
        assert_eq!(url.host(), "[2001:db8::1]");
        assert_eq!(url.port(), 3128);
        assert_eq!(url.to_url(), "https://[2001:db8::1]:3128");

        for (raw, scheme, port) in [
            ("socks5://host.test", ProxyScheme::Socks5, 1080),
            ("socks5h://host.test", ProxyScheme::Socks5h, 1080),
            ("http://host.test", ProxyScheme::Http, 80),
            ("https://host.test", ProxyScheme::Https, 443),
        ] {
            let url = ProxyUrl::parse(raw).unwrap();
            assert_eq!(url.scheme(), scheme);
            assert_eq!(url.port(), port);
        }

        let url = ProxyUrl::parse("http://user%40corp:p%40ss%2Fword@host.test:3128").unwrap();
        assert_eq!(
            url.to_url(),
            "http://user%40corp:p%40ss%2Fword@host.test:3128"
        );
    }

    #[test]
    fn invalid_proxy_urls_are_rejected_without_echoing_secrets() {
        for raw in [
            "proxy.example:8080",
            "ftp://proxy.example:8080",
            "http://proxy.example:0",
            "http://proxy.example:65536",
            "http://proxy.example:port",
            "http://proxy.example:",
            "http://proxy.example/path",
            "http://proxy.example/?q=1",
            "http://proxy.example#frag",
            "http://proxy.example:8080 extra",
            "http://proxy.example:8080\nnext",
            "http://proxy.exa\\mple:8080",
            "http://:secret@proxy.example:8080",
            "http://user@name@proxy.example:8080",
            "http://alice:p%zz@proxy.example:8080",
            "http://alice:pa$sword@proxy.example:8080",
            "http://alice:pa&ssword@proxy.example:8080",
            "http://-host.example:8080",
            "http://host..example:8080",
            "http://[not-ipv6]:8080",
            "",
        ] {
            let error = ProxyUrl::parse(raw).unwrap_err();
            if !raw.is_empty() {
                assert!(!error.to_string().contains(raw), "error echoed {raw:?}");
            }
        }
        assert!(ProxyUrl::parse(&format!("http://host.test:8080/{}", "a".repeat(2000))).is_err());
        assert_eq!(
            ProxyUrl::parse("file://proxy.example"),
            Err(ProxyUrlError::UnsupportedScheme)
        );
    }

    #[test]
    fn url_debug_display_and_display_mapping_never_show_userinfo() {
        let url = ProxyUrl::parse(HTTP).unwrap();
        for surface in [
            url.safe_display(),
            url.to_string(),
            format!("{url:?}"),
            safe_url_display(HTTP),
            safe_url_display("not a url with S3cr3t-proxy-password in it"),
        ] {
            assert!(!surface.contains(SECRET), "leaked in {surface:?}");
            assert!(!surface.contains("alice"), "leaked userinfo in {surface:?}");
        }
        assert_eq!(
            url.safe_display(),
            "http://<credentials>@proxy.example:8080"
        );
        assert_eq!(safe_url_display(HTTP), url.safe_display());
    }

    #[test]
    fn manual_mode_maps_to_mpv_env_and_yt_dlp() {
        let config = manual();
        config.validate().unwrap();
        let launch = config.launch();

        assert_eq!(launch.mpv, vec![("http-proxy".to_owned(), HTTP.to_owned())]);
        assert_eq!(launch.ytdlp_args(), ["--proxy", HTTP]);
        assert_eq!(launch.env[0], ("HTTP_PROXY", HTTP.to_owned()));
        assert_eq!(launch.env[1], ("HTTPS_PROXY", HTTPS.to_owned()));
        assert_eq!(launch.env[2], ("ALL_PROXY", SOCKS.to_owned()));
        let no_proxy = &launch.env[3].1;
        assert_eq!(launch.env[3].0, "NO_PROXY");
        assert!(no_proxy.starts_with("localhost,127.0.0.1,::1,"));
        assert!(no_proxy.contains("example.com"));
        assert!(no_proxy.contains("192.168.1.10"));
        assert!(!no_proxy.contains("proxy.example"));
    }

    #[test]
    fn fallback_uses_one_url_for_all_protocols() {
        let config = ProxyConfig {
            mode: ProxyMode::Manual,
            socks5: Some(SOCKS.into()),
            ..ProxyConfig::default()
        };
        config.validate().unwrap();
        let launch = config.launch();
        assert_eq!(launch.mpv.len(), 1);
        assert_eq!(launch.mpv[0].1, SOCKS);
        assert_eq!(launch.ytdlp_args(), ["--proxy", SOCKS]);
        assert_eq!(
            launch.env,
            vec![
                ("HTTP_PROXY", SOCKS.to_owned()),
                ("HTTPS_PROXY", SOCKS.to_owned()),
                ("ALL_PROXY", SOCKS.to_owned()),
                ("NO_PROXY", "localhost,127.0.0.1,::1".to_owned()),
            ]
        );
    }

    #[test]
    fn off_and_system_modes_never_set_a_proxy_url() {
        let off = ProxyConfig::default();
        let launch = off.launch();
        assert!(launch.mpv.is_empty());
        assert!(launch.ytdlp_args().is_empty());
        assert_eq!(launch.env, vec![("NO_PROXY", "*".to_owned())]);

        let system = ProxyConfig {
            mode: ProxyMode::System,
            http: Some(HTTP.into()),
            bypass: vec![".example.com".into()],
            ..ProxyConfig::default()
        };
        system.validate().unwrap();
        let launch = system.launch();
        assert!(launch.mpv.is_empty());
        assert!(launch.ytdlp_args().is_empty());
        assert_eq!(
            launch.env,
            vec![("NO_PROXY", "localhost,127.0.0.1,::1,example.com".to_owned())]
        );
    }

    #[test]
    fn bypass_matching_handles_hosts_suffixes_and_loopback() {
        let bypass = vec![
            ".Example.com".into(),
            "*.local".into(),
            "192.168.1.10".into(),
        ];
        for host in [
            "localhost",
            "127.0.0.2",
            "[::1]",
            "a.localhost",
            "example.com",
            "cdn.example.com",
            "PRINTER.local",
            "192.168.1.10",
        ] {
            assert!(bypass_matches(host, &bypass), "should bypass {host}");
        }
        for host in ["notexample.com", "example.org", "10.0.0.1", "192.168.1.11"] {
            assert!(!bypass_matches(host, &bypass), "should not bypass {host}");
        }
        assert!(bypass_matches("127.0.0.1", &[]));
        assert!(bypass_matches("::1", &[]));
        assert!(!bypass_matches("example.com", &[]));
        assert!(is_loopback_host("LOCALHOST."));
        assert!(!is_loopback_host("localhost.example"));
    }

    #[test]
    fn validation_rejects_wrong_scheme_families_and_bad_fields() {
        let config = ProxyConfig {
            mode: ProxyMode::Manual,
            http: Some(SOCKS.into()),
            ..ProxyConfig::default()
        };
        assert_eq!(
            config.validate(),
            Err(ProxyConfigError::WrongScheme("http"))
        );

        let config = ProxyConfig {
            mode: ProxyMode::Manual,
            socks5: Some(HTTPS.into()),
            ..ProxyConfig::default()
        };
        assert_eq!(
            config.validate(),
            Err(ProxyConfigError::WrongScheme("socks5"))
        );

        let config = ProxyConfig {
            mode: ProxyMode::Manual,
            ..ProxyConfig::default()
        };
        assert_eq!(config.validate(), Err(ProxyConfigError::MissingManualProxy));

        let config = ProxyConfig {
            http: Some("http://host.test:8080 path".into()),
            ..ProxyConfig::default()
        };
        assert_eq!(config.validate(), Err(ProxyConfigError::InvalidUrl("http")));

        for key in [
            "",
            "bad key",
            "a\0b",
            "bad/slash",
            &"k".repeat(MAX_KEY_LEN + 1),
        ] {
            let config = ProxyConfig {
                credential_key: Some(key.into()),
                ..ProxyConfig::default()
            };
            assert_eq!(
                config.validate(),
                Err(ProxyConfigError::InvalidCredentialKey)
            );
        }
        for entry in ["", "has space", "*", "-bad.example", "a..b"] {
            let config = ProxyConfig {
                bypass: vec![entry.into()],
                ..ProxyConfig::default()
            };
            assert_eq!(config.validate(), Err(ProxyConfigError::InvalidBypassEntry));
        }
        let config = ProxyConfig {
            bypass: vec!["host.test".into(); MAX_BYPASS_ENTRIES + 1],
            ..ProxyConfig::default()
        };
        assert_eq!(
            config.validate(),
            Err(ProxyConfigError::TooManyBypassEntries)
        );
    }

    #[test]
    fn credential_reference_reports_presence_only() {
        let mut config = manual();
        assert_eq!(
            config.credential_presence(&FakePresence::default()),
            KeyPresence::Missing
        );

        let mut presence = FakePresence::default();
        presence
            .keys
            .insert("nova-player/proxy-main".into(), SECRET.into());
        config.credential_key = Some("main".into());
        config.validate().unwrap();
        assert_eq!(
            config.credential_target_name().as_deref(),
            Some("nova-player/proxy-main")
        );
        assert_eq!(
            config.credential_presence(&presence),
            KeyPresence::Configured
        );
        assert_eq!(
            config.credential_presence(&FakePresence::default()),
            KeyPresence::Missing
        );

        presence
            .keys
            .insert("nova-player/proxy-main".into(), String::new());
        assert_eq!(
            config.credential_presence(&presence),
            KeyPresence::InvalidFormat
        );
    }

    #[test]
    fn no_secret_appears_in_debug_display_or_serialized_display_surfaces() {
        let config = ProxyConfig {
            credential_key: Some("main".into()),
            ..manual()
        };
        for surface in [
            format!("{config:?}"),
            config.safe_display(),
            format!("{:?}", config.launch()),
        ] {
            assert!(!surface.contains(SECRET), "leaked in {surface:?}");
            assert!(!surface.contains("alice"), "leaked user in {surface:?}");
            assert!(!surface.contains("main"), "leaked key name in {surface:?}");
        }

        let launch = config.launch();
        let redacted = launch.redacted();
        for surface in [
            format!("{redacted:?}"),
            format!("{:?}", redacted.mpv),
            format!("{:?}", redacted.env),
            format!("{:?}", redacted.ytdlp_args()),
        ] {
            assert!(!surface.contains(SECRET), "leaked in {surface:?}");
        }
        // Full values stay intact for the process-launch boundary.
        assert!(format!("{launch:?}").contains("<credentials>"));
        assert!(launch.mpv[0].1.contains(SECRET));
        assert!(launch.ytdlp_args()[1].contains(SECRET));
        assert!(launch.env[0].1.contains(SECRET));

        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("credential_key"));
        assert!(json.contains("credential_key\":\"main\""));
        assert!(!json.contains("credential_secret"));
        assert!(!json.contains("credential_password"));
        let back: ProxyConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, config);
        let defaults: ProxyConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(defaults, ProxyConfig::default());
    }
}

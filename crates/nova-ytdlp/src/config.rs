//! Provider configuration: executable discovery, cookies, proxy and headers.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::YtdlpError;
use crate::headers::Headers;
use crate::urls::ProxyUrl;

/// Default overall extraction timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// Hard cap for the overall extraction timeout.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(600);

/// Where yt-dlp should read authentication cookies from.
#[derive(Clone, PartialEq, Eq, Default)]
pub enum CookieSource {
    /// No cookie flag. yt-dlp's own default is used.
    #[default]
    None,
    /// A Netscape-format cookie file.
    File(PathBuf),
    /// A browser identifier such as `firefox` or `chrome`.
    Browser(String),
}

impl fmt::Debug for CookieSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::File(_) => f.write_str("File(<redacted>)"),
            Self::Browser(browser) => f.debug_tuple("Browser").field(browser).finish(),
        }
    }
}

impl CookieSource {
    /// Validate a browser identifier. Profiles and keyring selectors are not
    /// accepted: keep the value a plain identifier so it cannot become a path.
    pub fn browser(identifier: impl Into<String>) -> Result<Self, YtdlpError> {
        let identifier = identifier.into();
        validate_browser(&identifier)?;
        Ok(Self::Browser(identifier))
    }
}

/// All non-executable yt-dlp options used by the bridge.
#[derive(Clone, PartialEq)]
pub struct YtdlpOptions {
    /// Cookie source. Values are never logged.
    pub cookies: CookieSource,
    /// Optional proxy, including SOCKS. Credentials are never logged.
    pub proxy: Option<ProxyUrl>,
    /// Headers added to yt-dlp's own requests, for example `Authorization`.
    pub request_headers: Headers,
    /// Raw `--extractor-args` values, for example `youtube:player_client=tv`.
    pub extractor_args: Vec<String>,
    /// Optional yt-dlp network timeout.
    pub socket_timeout: Option<Duration>,
    /// Overall deadline for one extraction.
    pub timeout: Duration,
}

impl Default for YtdlpOptions {
    fn default() -> Self {
        Self {
            cookies: CookieSource::None,
            proxy: None,
            request_headers: Headers::default(),
            extractor_args: Vec::new(),
            socket_timeout: None,
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

impl fmt::Debug for YtdlpOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("YtdlpOptions")
            .field("cookies", &self.cookies)
            .field("proxy", &self.proxy)
            .field("request_headers", &self.request_headers)
            .field("extractor_args", &self.extractor_args.len())
            .field("socket_timeout", &self.socket_timeout)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl YtdlpOptions {
    /// Validate values that cannot fail at construction time.
    pub fn validate(&self) -> Result<(), YtdlpError> {
        if self.timeout.is_zero() || self.timeout > MAX_TIMEOUT {
            return Err(YtdlpError::InvalidOptions(
                "timeout must be greater than zero and at most 600 seconds",
            ));
        }
        if self
            .socket_timeout
            .is_some_and(|timeout| timeout.is_zero() || timeout > MAX_TIMEOUT)
        {
            return Err(YtdlpError::InvalidOptions(
                "socket timeout must be greater than zero and at most 600 seconds",
            ));
        }
        match &self.cookies {
            CookieSource::None => {}
            CookieSource::File(path) => validate_cookie_file(path)?,
            CookieSource::Browser(browser) => validate_browser(browser)?,
        }
        if self.extractor_args.len() > 8 {
            return Err(YtdlpError::InvalidOptions(
                "at most 8 extractor arguments are allowed",
            ));
        }
        for argument in &self.extractor_args {
            validate_extractor_arg(argument)?;
        }
        // Headers are validated on construction; re-check in case a future
        // caller gains mutable access.
        Headers::from_pairs(self.request_headers.iter())?;
        Ok(())
    }
}

fn validate_cookie_file(path: &Path) -> Result<(), YtdlpError> {
    let text = path.to_string_lossy();
    if text.is_empty() || text.len() > 4096 || text.chars().any(char::is_control) || !path.is_file()
    {
        return Err(YtdlpError::CookieFileMissing);
    }
    Ok(())
}

fn validate_browser(browser: &str) -> Result<(), YtdlpError> {
    if browser.is_empty()
        || browser.len() > 64
        || !browser
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'+' | b'-'))
    {
        return Err(YtdlpError::InvalidOptions(
            "invalid browser identifier; use a name such as chrome or firefox",
        ));
    }
    Ok(())
}

fn validate_extractor_arg(argument: &str) -> Result<(), YtdlpError> {
    let argument = argument.trim();
    let Some((extractor, args)) = argument.split_once(':') else {
        return Err(YtdlpError::InvalidOptions(
            "extractor arguments must use IE_KEY:ARGS",
        ));
    };
    if extractor.is_empty()
        || extractor.len() > 64
        || args.is_empty()
        || args.len() > 4096
        || argument.len() > 4096
        || argument.chars().any(char::is_control)
        || !extractor
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    {
        return Err(YtdlpError::InvalidOptions("invalid extractor arguments"));
    }
    Ok(())
}

/// Discover yt-dlp without invoking it.
///
/// Order: `NOVA_YTDLP`, the current executable's directory, `PATH`, then the
/// usual Windows install locations. A `.bat`/`.cmd` script is never accepted.
pub fn find_ytdlp() -> Option<PathBuf> {
    #[cfg(windows)]
    const NAME: &str = "yt-dlp.exe";
    #[cfg(not(windows))]
    const NAME: &str = "yt-dlp";

    if let Some(path) = std::env::var_os("NOVA_YTDLP") {
        let path = PathBuf::from(path);
        if is_executable(&path) {
            return Some(path);
        }
    }

    let mut candidates = Vec::new();
    if let Ok(executable) = std::env::current_exe() {
        if let Some(directory) = executable.parent() {
            candidates.push(directory.join(NAME));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|directory| directory.join(NAME)));
    }
    #[cfg(windows)]
    if let Some(base) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(
            PathBuf::from(base)
                .join("Programs")
                .join("yt-dlp")
                .join(NAME),
        );
    }
    candidates.into_iter().find(|path| is_executable(path))
}

pub(crate) fn is_executable(path: &Path) -> bool {
    path.is_file()
        && !path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("bat") || extension.eq_ignore_ascii_case("cmd")
            })
}

#[cfg(test)]
mod tests {
    use super::{find_ytdlp, CookieSource, YtdlpOptions};
    use crate::headers::Headers;
    use crate::urls::ProxyUrl;
    use std::time::Duration;

    #[test]
    fn defaults_are_valid() {
        YtdlpOptions::default().validate().unwrap();
    }

    #[test]
    fn rejects_zero_and_absurd_timeouts() {
        assert!(YtdlpOptions {
            timeout: Duration::ZERO,
            ..YtdlpOptions::default()
        }
        .validate()
        .is_err());
        assert!(YtdlpOptions {
            timeout: Duration::from_secs(601),
            ..YtdlpOptions::default()
        }
        .validate()
        .is_err());
        assert!(YtdlpOptions {
            timeout: Duration::from_millis(1),
            ..YtdlpOptions::default()
        }
        .validate()
        .is_ok());
    }

    #[test]
    fn rejects_paths_and_profiles_as_browser_identifiers() {
        assert!(CookieSource::browser("firefox").is_ok());
        assert!(CookieSource::browser("chrome:Profile 1").is_err());
        assert!(CookieSource::browser("C:\\Users\\me").is_err());
        assert!(CookieSource::browser("").is_err());
    }

    #[test]
    fn validates_extractor_arguments() {
        let valid = YtdlpOptions {
            extractor_args: vec!["youtube:player_client=tv,mweb".into()],
            ..YtdlpOptions::default()
        };
        assert!(valid.validate().is_ok());
        for argument in ["youtube", "youtube:", "bad key:value"] {
            let options = YtdlpOptions {
                extractor_args: vec![argument.into()],
                ..YtdlpOptions::default()
            };
            assert!(options.validate().is_err(), "{argument:?} was accepted");
        }
    }

    #[test]
    fn debug_never_prints_cookie_paths_proxy_credentials_or_header_values() {
        let options = YtdlpOptions {
            cookies: CookieSource::File("C:\\secret\\cookies.txt".into()),
            proxy: Some(ProxyUrl::parse("http://user:pass@127.0.0.1:8080").unwrap()),
            request_headers: Headers::from_pairs([("Authorization", "Bearer SECRET")]).unwrap(),
            ..YtdlpOptions::default()
        };
        let debug = format!("{options:?}");
        assert!(!debug.contains("secret"));
        assert!(!debug.contains("pass"));
        assert!(!debug.contains("SECRET"));
        assert!(debug.contains("Authorization"));
    }

    #[test]
    fn discovery_is_optional_and_never_panics() {
        let _ = find_ytdlp();
    }
}

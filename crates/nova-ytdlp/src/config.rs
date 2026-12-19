//! Provider configuration: executable discovery, cookies, proxy and headers.

use std::fmt;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use url::Url;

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
    /// Headers added to yt-dlp's requests and propagated as origin-scoped
    /// defaults onto resolved direct media tracks.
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
    if argument != argument.trim() {
        return Err(YtdlpError::InvalidOptions(
            "extractor arguments must not contain leading or trailing whitespace",
        ));
    }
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
/// Order: `NOVA_YTDLP`, the current executable's directory, Nova's bundled
/// `tools` directory, Nova's user tools directory, `PATH`, then standard
/// Windows install locations. A `.bat`/`.cmd` script or non-executable file is
/// never accepted.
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
            candidates.push(directory.join("tools").join(NAME));
        }
    }
    if let Some(user_tools) = nova_user_tools_dir() {
        candidates.push(user_tools.join(NAME));
    }
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|directory| directory.join(NAME)));
    }
    #[cfg(windows)]
    {
        if let Some(base) = std::env::var_os("LOCALAPPDATA") {
            let local = PathBuf::from(base);
            candidates.push(local.join("Programs").join("yt-dlp").join(NAME));
            candidates.push(
                local
                    .join("Microsoft")
                    .join("WinGet")
                    .join("Links")
                    .join(NAME),
            );
        }
        if let Some(base) = std::env::var_os("APPDATA") {
            candidates.push(PathBuf::from(base).join("yt-dlp").join(NAME));
        }
        for key in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
            if let Some(base) = std::env::var_os(key) {
                candidates.push(PathBuf::from(base).join("yt-dlp").join(NAME));
            }
        }
        if let Some(home) = std::env::var_os("USERPROFILE") {
            let home = PathBuf::from(home);
            candidates.push(
                home.join("scoop")
                    .join("apps")
                    .join("yt-dlp")
                    .join("current")
                    .join(NAME),
            );
            candidates.push(home.join("scoop").join("shims").join(NAME));
        }
    }
    candidates.into_iter().find(|path| is_executable(path))
}

fn nova_user_tools_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(|local| PathBuf::from(local).join("nova-player").join("tools"))
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(xdg).join("nova-player").join("tools"));
        }
        std::env::var_os("HOME").map(|home| {
            PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("nova-player")
                .join("tools")
        })
    }
}

pub(crate) fn is_executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    if path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("bat") || extension.eq_ignore_ascii_case("cmd")
        })
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let Ok(metadata) = fs::metadata(path) else {
            return false;
        };
        if metadata.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    true
}

/// Read domain-, path-, and Secure-scoped cookies for `media_url` from a
/// Netscape-format cookie file (`CookieSource::File`).
pub(crate) fn cookies_for_url_from_netscape_file(
    cookie_file: &Path,
    media_url: &str,
) -> Vec<(String, String)> {
    let Ok(text) = fs::read_to_string(cookie_file) else {
        return Vec::new();
    };
    let Ok(parsed) = Url::parse(media_url) else {
        return Vec::new();
    };
    let Some(host) = parsed.host_str() else {
        return Vec::new();
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let req_path = if parsed.path().is_empty() {
        "/"
    } else {
        parsed.path()
    };
    let is_https = parsed.scheme() == "https";
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());

    let mut matched = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let line = if let Some(rest) = line.strip_prefix("#HttpOnly_") {
            rest
        } else if line.starts_with('#') {
            continue;
        } else {
            line
        };
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() != 7 {
            continue;
        }
        let raw_domain = fields[0].trim();
        let include_subdomains =
            fields[1].trim().eq_ignore_ascii_case("true") || raw_domain.starts_with('.');
        let cookie_domain = raw_domain
            .trim_start_matches('.')
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let cookie_path = fields[2].trim();
        let secure_only = fields[3].trim().eq_ignore_ascii_case("true");
        let expires = fields[4].trim().parse::<u64>().ok();
        let name = fields[5].trim();
        let value = fields[6].trim();

        if cookie_domain.is_empty()
            || name.is_empty()
            || name
                .chars()
                .any(|c| c.is_control() || matches!(c, ';' | '=' | ' '))
            || value.chars().any(|c| c.is_control() || c == ';')
        {
            continue;
        }
        if secure_only && !is_https {
            continue;
        }
        if let Some(exp) = expires {
            if exp != 0 && exp < now_secs {
                continue;
            }
        }
        if !domain_matches(&host, &cookie_domain, include_subdomains) {
            continue;
        }
        if !path_matches(req_path, cookie_path) {
            continue;
        }
        matched.push((name.to_owned(), value.to_owned()));
    }
    matched
}

pub(crate) fn domain_matches(host: &str, cookie_domain: &str, include_subdomains: bool) -> bool {
    if host == cookie_domain {
        return true;
    }
    if !include_subdomains {
        return false;
    }
    let is_ip = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .is_ok();
    if is_ip || !cookie_domain.contains('.') {
        return false;
    }
    host.strip_suffix(cookie_domain)
        .is_some_and(|prefix| prefix.ends_with('.'))
}

pub(crate) fn path_matches(req_path: &str, cookie_path: &str) -> bool {
    let cookie_path = if cookie_path.is_empty() {
        "/"
    } else {
        cookie_path
    };
    if req_path == cookie_path {
        return true;
    }
    if let Some(rest) = req_path.strip_prefix(cookie_path) {
        return cookie_path.ends_with('/') || rest.starts_with('/');
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{cookies_for_url_from_netscape_file, find_ytdlp, CookieSource, YtdlpOptions};
    use crate::headers::Headers;
    use crate::urls::ProxyUrl;
    use std::fs;
    use std::time::Duration;

    #[test]
    fn defaults_are_valid() {
        std::env::set_var("NOVA_MUTE", "1");
        YtdlpOptions::default().validate().unwrap();
    }

    #[test]
    fn rejects_zero_and_absurd_timeouts() {
        std::env::set_var("NOVA_MUTE", "1");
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
        std::env::set_var("NOVA_MUTE", "1");
        assert!(CookieSource::browser("firefox").is_ok());
        assert!(CookieSource::browser("chrome:Profile 1").is_err());
        assert!(CookieSource::browser("C:\\Users\\me").is_err());
        assert!(CookieSource::browser("").is_err());
    }

    #[test]
    fn validates_extractor_arguments_including_whitespace_rejection() {
        std::env::set_var("NOVA_MUTE", "1");
        let valid = YtdlpOptions {
            extractor_args: vec!["youtube:player_client=tv,mweb".into()],
            ..YtdlpOptions::default()
        };
        assert!(valid.validate().is_ok());
        for argument in [
            "youtube",
            "youtube:",
            "bad key:value",
            " youtube:player_client=tv",
            "youtube:player_client=tv ",
        ] {
            let options = YtdlpOptions {
                extractor_args: vec![argument.into()],
                ..YtdlpOptions::default()
            };
            assert!(options.validate().is_err(), "{argument:?} was accepted");
        }
    }

    #[test]
    fn debug_never_prints_cookie_paths_proxy_credentials_or_header_values() {
        std::env::set_var("NOVA_MUTE", "1");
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
    fn netscape_cookie_jar_scopes_by_domain_path_secure_and_expiry() {
        std::env::set_var("NOVA_MUTE", "1");
        let path = std::env::temp_dir().join(format!(
            "nova-ytdlp-netscape-unit-{}.txt",
            std::process::id()
        ));
        fs::write(
            &path,
            "# Netscape HTTP Cookie File\n\
             .fixture.test\tTRUE\t/\tTRUE\t0\tsid\tALPHA\n\
             #HttpOnly_cdn.fixture.test\tFALSE\t/v\tTRUE\t4102444800\tcdn_tok\tBETA\n\
             .fixture.test\tTRUE\t/\tFALSE\t1\texpired\tOLD\n\
             other.test\tFALSE\t/\tFALSE\t0\tleak\tNOPE\n",
        )
        .unwrap();

        let https_cdn =
            cookies_for_url_from_netscape_file(&path, "https://cdn.fixture.test/v/18.mp4?token=1");
        assert_eq!(
            https_cdn,
            vec![
                ("sid".to_owned(), "ALPHA".to_owned()),
                ("cdn_tok".to_owned(), "BETA".to_owned()),
            ]
        );

        let http_downgrade =
            cookies_for_url_from_netscape_file(&path, "http://cdn.fixture.test/v/18.mp4");
        assert!(http_downgrade.is_empty());

        let unrelated =
            cookies_for_url_from_netscape_file(&path, "https://unrelated.example/v/18.mp4");
        assert!(unrelated.is_empty());

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn discovery_is_optional_and_never_panics() {
        std::env::set_var("NOVA_MUTE", "1");
        let _ = find_ytdlp();
    }
}
